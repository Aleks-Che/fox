# Domain V1 Audit: GPU Core & Performance (`vodka-main` v0.6.3 vs VIctory `windows10`)

> **Target Platform:** Windows 10 x64 · RTX 4080 Super (16 GB VRAM) · AMD Ryzen 7 7800X3D (8C/16T single CCD, homogeneous Zen 4, no E-cores) · 64 GB DDR5 RAM  
> **Repo Baseline:** VIctory (`crates/victory-*`, `apps/victory/`, branch `windows10`) vs VODKA v0.6.3 (`vodka-main/crates/larp-*`, `vodka-main/apps/larp/`)  
> **Policy Check:** All recommended changes are pure Rust (`.rs`) under `crates/victory-*` / `apps/victory/`, zero C++ dependencies, zero binary payloads, zero NUL bytes, zero long hex/base64 runs, compliant with `xtask/src/policy.rs`.

---

## Executive Summary

| Item ID | Feature | Verdict | Priority | Effort | Cache Impact | Target Files in VIctory |
|---|---|---|---|---|---|---|
| **V1.1** | COM-pinning in `list/thin.rs` (+ pool bounds) / `thin/adapt.rs` | **`VODKA-BETTER`** (`thin.rs`) / **`SKIP`** (`adapt.rs`) | **P0** (crash fix) | **S** | None (0%) | `crates/victory-gpu/src/list/thin.rs` |
| **V1.2** | `FenceRef` COM retention (`#3033`) + `queue::release` lock fix + unlocked `SetEvent` / NULL-event wait + 25ms `WaitOnAddress` hook | **`VODKA-BETTER`** | **P0** (`FenceRef` + `queue::release`), **P2** (`SetEvent`/hook) | **S** (P0) / **M** (full) | None (0%) | `crates/victory-gpu/src/fence.rs`, `queue.rs`, `queue/behind.rs`, `host.rs` |
| **V1.3** | True Async Compute Queue (`queues.rs`) + disjoint upload fast-path (`host/copy_stream.rs`) | **`SKIP`** (`queues.rs`) / **`NEW`** (`copy_stream.rs` optional) | **P3** | **XL** (`queues.rs`) / **S** (`copy_stream`) | None (0%) | N/A (`queues.rs`); `crates/victory-gpu/src/host/send.rs` (if fast-path wanted) |
| **V1.4** | Split `sendprep` submissions (`host/sendprep.rs`, `LARP_SEND_AS_PREPARED`) | **`SKIP`** | **P3** | **L** | None (0%) | N/A (VIctory uses `queue/behind.rs` async submit + `VICTORY_JOIN_PARTS` + `card_steps`) |
| **V1.5** | NVIDIA DXCache working-set trimmer (`drivercache.rs`) | **`NEW`** | **P2** | **S** | None (0%) | `crates/victory-gpu/src/drivercache.rs` (new), `lib.rs` / `host.rs` |
| **V1.6** | Non-blocking `sweepfree` + bounded `cardwait` GPU hang watchdog | **`COMPLEMENTARY`** (`sweepfree`: **`OURS-BETTER`**, `cardwait`: **`NEW`**) | **P1** (`cardwait`) | **S** | None (0%) | `crates/victory-gpu/src/host/cardwait.rs` (new), `crates/victory-gpu/src/host.rs` |
| **V1.7** | `watch.rs` & `shadow/` (`cold_skip.rs`, `objdirect.rs`, 64-way striping, 4 KiB dirty tracking) | **`OURS-BETTER`** (**`SKIP`**) | **P3** | — | None (0%) | None — **DO NOT REGRESS** `watch.rs` / `shadow.rs` / `land.rs` |
| **V1.8** | Descriptor & heap engine (`remake` on placed view, `#1836` heap eviction, `byteviews`, `heapfeed/direct.rs`, `descriptor/stage.rs`) | **`COMPLEMENTARY`** (`remake` + `#1836`: **`VODKA-BETTER`**; `byteviews`/`stripes`: **`OURS-BETTER`**; `direct`/`stage`: **`SKIP`**) | **P1** (`remake` + `#1836`) | **S** | None (0%) | `crates/victory-gpu/src/descriptor.rs`, `descriptor/host.rs`, `memory.rs` |
| **V1.9** | Texture streaming, mips, `detile_gpu.rs`, zoom-stutter fixes, `#3635` multi-threaded CPU detile, `placeline` | **`COMPLEMENTARY`** (`#3635` CPU detile: **`NEW`**; `gpudetile`/`tiles`/`residency`: **`OURS-BETTER`**; hooks: **`SKIP`**) | **P1/P2** (`#3635` detile) | **S** | None (0%) | `crates/victory-formats/src/texture.rs` |
| **V1.10** | PSO compilation (`cullfirst.rs`, `samplers.rs`, `manifest.rs`, `DROP_DXIL`, EcoQoS, headroom guard, `BG_ECORES`) | **`COMPLEMENTARY`** (`cullfirst.rs`: **`NEW`**; `samplers`/`journal`/`known`: **`OURS-BETTER`**; rest **`EQUIVALENT`**; `BG_ECORES`: **`SKIP`** on 7800X3D) | **P1** (`cullfirst.rs`) | **S** | **0%** (no shader/PSO cache invalidation) | `crates/victory-gpu/src/pipeline/cullfirst.rs` (new), `pipeline/make.rs` |
| **V1.11** | Frame pacing spin-sleep + MMCSS, `safecopy.rs` AVX2, `mimalloc` purge/commit tuning, Fat LTO, `slotfree`/`subrender`/D3D12MA | **`COMPLEMENTARY`** (spin-sleep + `mimalloc` opts: **`NEW`**; LTO/`safecopy`: **`OURS-BETTER`**; MMCSS/`slotfree`/`subrender`/D3D12MA: **`SKIP`**) | **P1** (`frame.rs` spin-sleep), **P2** (`mimalloc` opts) | **S** | None (0%) | `crates/victory-gpu/src/frame.rs`, `crates/victory-gpu/src/heap.rs` |

### Top Actionable Priorities (Zero Cache Invalidation, All Effort `S`)
1. **P0 (Crash Fixes):** **V1.1** COM-pinning in `list/thin.rs` (directly addresses the observed `nvwgf2umx.dll+0x76de84 0xC0000005` UAF crash!) + **V1.2** `FenceRef` COM retention in `queue.rs`/`queue/behind.rs`/`host.rs` + `queue::release` `WAITING` race fix.
2. **P1 (Correctness, Stability & Pacing):** **V1.8** `remake` on placed SRV/UAV create (fixes stale/black views) + `#1836` `memory::forget_heap` on `HostHeap` drop; **V1.6** `cardwait.rs` bounded GPU fence waits with `GetDeviceRemovedReason()`; **V1.10** `cullfirst.rs` synchronous compilation of culling/HiZ shaders (fixes flickering trees/objects during PSO compile); **V1.11** `frame.rs` 1.5 ms spin-sleep tail (eliminates 0.5–1.5 ms timer jitter when FPS-capped); **V1.9** `#3635` multi-threaded row-band CPU detile for `>= 16 MiB` mips.
3. **P2 (Memory Hygiene & Polish):** **V1.5** `drivercache.rs` NVIDIA DXCache working-set trimmer; **V1.11** `mimalloc` `PURGE_DELAY=200` + `PAGE_COMMIT_ON_DEMAND=1` tuning; **V1.2** unlocked `SetEvent` + Condvar NULL-event wait in `fence.rs`.

---

## Detailed Technical Audit (V1.1 – V1.11)

---

### V1.1 — COM-Pinning in `list/thin.rs` + `list/thin/adapt.rs`

- **Verdict:** **`VODKA-BETTER`** on `list/thin.rs` (**P0**, Effort **S**) · **`SKIP`** on `list/thin/adapt.rs`
- **Cache Impact:** None (0%)
- **Target Files:** `crates/victory-gpu/src/list/thin.rs`

#### Code-Level Evidence
- **CRITICAL P0 UAF VULNERABILITY IN VICTORY (`crates/victory-gpu/src/list/thin.rs`, 1,397 lines):**
  - `VICTORY_THIN=1` is enabled by default in the launcher and queues raw command words for asynchronous translation on `victory-list-*` worker threads.
  - `Front` (`crates/victory-gpu/src/list/thin.rs:85-94`) and `Inner` (`L378-394`) have **zero COM reference tracking** (`refs: Vec<This>` does not exist anywhere in the file).
  - Raw `This` COM pointers are cast straight to `u64` words without `IUnknown::AddRef`:
    - `begin` (`L117-133`): `pipeline: This`
    - `plain!` macro (`L754-806`): `SET_PIPELINE` (`pipeline`), `CLEAR_STATE` (`pipeline`), `COPY_BUFFER` (`dst`, `src`), `COPY_RESOURCE` / `COPY_RESOURCE_X` (`dst`, `src`), `RESOLVE` (`dst`, `src`), `QUERY_BEGIN` / `QUERY_END` / `RESOLVE_QUERIES` (`heap`, `dst`), `EXECUTE_INDIRECT` (`signature`, `args`, `count`)
    - `barrier` (`L926-931`): `Barrier` structs contain raw `resource` pointers copied inline
    - **`barrier_groups` (`L932-953`) — VIctory-specific hazard!** When `PackedGroups::Narrow(items)` is taken (`L941-948`), each `CompactBarrier` (`crates/victory-gpu/src/list.rs:2821-2829`) stores `resource: This`! This must ALSO be pinned!
    - `heaps` (`L966-969`): raw `This` heap pointers copied into the word stream
    - `copy_texture_region` (`L1049-1077`): `dst->resource` and `src->resource` inside `CopyLocation`
  - If the title calls `Release()` on a transient buffer, texture, PSO, query heap, command signature, or descriptor heap after recording into a thin list (e.g., before/during worker translation), the worker thread dereferences freed memory -> `0xC0000005` inside our object deref or `nvwgf2umx.dll` (directly matching the observed `nvwgf2umx.dll+0x76de84 0xC0000005` crash!).
  - **Secondary leaks/contention in VIctory `thin.rs`:**
    - `WORDS` pool has no byte cap and no thread-local recycle cache (VODKA caps `WORDS` at `POOL_BYTES = 8 MiB` + `TLS_WORDS` per thread: `vodka-main/crates/larp-gpu/src/list/thin.rs:335-430`).
    - `BACKS` pool is unbounded (VODKA caps `BACKS_MOST = 256`: `L639-647`).
    - Worker priority is default normal (VODKA adds `LARP_THIN_PRIORITY` / `THREAD_PRIORITY_ABOVE_NORMAL`: `L704-713`).
- **VODKA (`vodka-main/crates/larp-gpu/src/list/thin.rs`, 1,919 lines):**
  - Implements `com_add_ref` / `com_release` via COM vtable slots 1 and 2 (`L145-166`).
  - `Front::retain(ptr)` (`L190-236, 292-299`) skips null and deduplicates consecutive identical pointers via `last_ref: This`, pushing onto `Front::refs: Vec<This>`.
  - `hand_over()` (`L649-652`) transfers `front.refs` into `Recording::inner.refs` (`L569-578`).
  - Pins all COM pointers in `begin`, `plain!` (`L1005-1051`), `barrier` (`L1218-1240`), `heaps` (`L1255-1265`), and `copy_texture_region` (`L1310-1325`).
  - Releases `refs` once `CLOSE` finishes translating (`L1453-1465`) or in `Recording::drop` / `Front::leave` if abandoned.
  - Uses `waiters: AtomicU32` (`L449`) to avoid spurious `Condvar::notify_all` when nobody is waiting, and `back_ptr: AtomicUsize` (`L451`).
- **Why `vodka-main/crates/larp-gpu/src/list/thin/adapt.rs` (361 lines) is `SKIP`:**
  - `adapt.rs` exists solely because VODKA's title submitter thread synchronously blocks inside `thin::submitted` waiting for `victory-list-*` workers, and adaptively disables thin recording on lists that stall submission.
  - VIctory's `crates/victory-gpu/src/queue/behind.rs` runs an asynchronous submission thread (`victory-submit`), so the title thread **never** blocks on `thin::submitted`. Porting `adapt.rs` would add complexity and turn off thin parallelism unnecessarily.
- **DO NOT REGRESS (where VIctory is already better):**
  - Keep `VICTORY_THIN_COALESCE` (`L729-745`), `VICTORY_THIN_BAKE` inline sync for decoration bake pipelines (`L62-74, 137-170`), `keep_many_on_fast_cores` (`L601`), `PackedGroups::Narrow` (`L932-953`), and `THIN_PROF_BUCKETS` profiling (`L664-692`).

#### Win10 / Pareto Residency / Gotchas
- `IUnknown::AddRef`/`Release` are pure in-process COM vtable calls on our own `victory-gpu` wrapper objects (`crates/victory-gpu/src/object.rs`) — 100% OS-independent.
- **Gotcha #1 (`barrier_groups`):** Unlike VODKA, VIctory narrows Enhanced Barriers into `PackedGroups::Narrow(Vec<CompactBarrier>)` (`list/thin.rs:941-948`). You MUST retain `item.resource` for every `item` in `items`!
- **Gotcha #2 (`targets`/`clear_rtv`/`clear_dsv`):** Confirmed `record(handle)` (`thin.rs:1007, 1022, 1042`) snapshots the descriptor record words by value (no raw COM `This` pointer in `RtvRecord`), so those 3 ops don't need COM pinning.
- **Gotcha #3 (Release ordering):** Release `refs` **after** `super::close(list)` finishes (and outside `inner`'s lock!) so a `Release()` triggering `Drop` cannot deadlock on `thin` locks.

#### Implementation Recipe (`crates/victory-gpu/src/list/thin.rs`)
1. Add `unsafe fn com_add_ref(p: This)` and `unsafe fn com_release(p: This)` invoking vtable slots `[1]` and `[2]` when `!p.is_null()` (mirroring `vodka-main/crates/larp-gpu/src/list/thin.rs:145-166`).
2. Add `refs: Vec<This>` and `last_ref: This` to `Front`, and `refs: Vec<This>` to `Inner`. Add `Front::retain(&mut self, p: This)` (no-op if null or `p == self.last_ref`, else `com_add_ref(p)`, push to `self.refs`, update `self.last_ref`).
3. Call `front.retain(...)` on every COM pointer argument:
   - `begin`: `pipeline`
   - `set_pipeline` / `clear_state`: `pipeline`
   - `copy_buffer_region`, `copy_resource`, `copy_resource_x`, `resolve`: `dst`, `src`
   - `query_begin`, `query_end`: `heap`; `resolve_queries`: `heap`, `dst`
   - `execute_indirect`: `signature`, `args`, `count`
   - `barrier`: inspect `Barrier` union (`transition.resource`, `aliasing.{before,after}`, `uav.resource`)
   - `barrier_groups`: in `PackedGroups::Narrow(items)` loop `for item in &items { front.retain(item.resource); }`
   - `heaps`: every non-null `This` in `items[..count]`
   - `copy_texture_region`: `(*dst).resource` and `(*src).resource`
4. Move `front.refs` into `Inner::refs` on `hand_over()` / `flush()` / `close()`; drain and `com_release` them **outside** the `Inner` mutex when `CLOSE` finishes translating, on `Front::leave`, and in `impl Drop for Recording`.
5. Bonus low-risk hardening from VODKA: cap `WORDS` pool at `8 MiB` + `TLS_WORDS` thread-local recycle, cap `BACKS` at `256`, add `waiters: AtomicU32` fast-path before `Condvar::notify_all`, and add `VICTORY_THIN_PRIORITY` (`THREAD_PRIORITY_ABOVE_NORMAL` optional/default).

---

### V1.2 — `FenceRef` COM Retention (`#3033`) + `WaitOnAddress` (25 ms) + `SetEventOnCompletion(NULL)`

- **Verdict:** **`VODKA-BETTER`** — **P0** for `FenceRef` + `queue::release` race (Effort **S**); **P2** for unlocked `SetEvent` / NULL-event Condvar wait & `fence_wait` detour (Effort **M**)
- **Cache Impact:** None (0%)
- **Target Files:** `crates/victory-gpu/src/fence.rs`, `crates/victory-gpu/src/queue.rs`, `crates/victory-gpu/src/queue/behind.rs`, `crates/victory-gpu/src/host.rs`

#### Code-Level Evidence
- **CRITICAL P0 UAFs IN VICTORY:**
  1. **Unpinned raw `usize` fence pointers across 3 modules:**
     - `crates/victory-gpu/src/queue.rs:51, 58`: `Held::Wait(usize, u64)` and `Held::Signal(usize, u64)` store raw `fence as usize` without COM `AddRef`.
     - `crates/victory-gpu/src/queue/behind.rs:473, 484, 486, 501`: `Job::Wait(usize, u64)`, `Job::Joined(..., Vec<(usize, u64)>)`, `Job::Signal(usize, u64)`, and `Ask::Wait(usize, u64)` all hold unpinned `usize` fence pointers across asynchronous submission to `victory-submit`!
     - `crates/victory-gpu/src/host.rs:6270`: `Late::Signal(usize, u64)` holds an unpinned `usize` fence pointer while flights are in flight. (Note: even VODKA missed `Late::Signal` at `vodka-main/crates/larp-gpu/src/host.rs:5827-5835` — fixing it in VIctory puts us **ahead** of VODKA!)
     - If the title destroys an `ID3D12Fence` while a queue `Wait`/`Signal` is still queued in `Held`, `behind.rs`, or `Late::Signal`, dereferencing `fence as *const Fence` causes a UAF crash.
  2. **`queue::release` UAF race (`crates/victory-gpu/src/queue.rs:566-573`):**
     - VIctory frees the `Queue` object (`Box::from_raw`) **before** removing its pointer from the global `WAITING` list, racing with concurrent `release_held()` iterating `WAITING`!
     - VODKA (`vodka-main/crates/larp-gpu/src/queue.rs:768-776`) acquires `RELEASING` + `WAITING`, removes the queue and extracts `held` while locked, drops locks, and releases `held` via `release_boxed_held` before freeing `Queue`.
- **Fence signaling & `SetEventOnCompletion(NULL)`:**
  - VIctory `crates/victory-gpu/src/fence.rs:118-201`:
    - **ALREADY GOOD (DO NOT REGRESS):** Supports `ID3D12Fence1` with all 5 GUIDs and ALREADY calls `WakeByAddressAll(&fence.value)` (`fence.rs:199`, `queue.rs:966, 978`) and `WaitOnAddress`!
    - **GAP #1:** Holds `fence.waiters` mutex across `SetEvent(...)` syscalls (`fence.rs:180-198`), blocking other threads registering waits while the kernel wakes threads.
    - **GAP #2:** `SetEventOnCompletion(value, NULL)` has a hardcoded **250 ms** wait timeout after which it returns `E_NOTIMPL` (`fence.rs:130-155`). Under heavy shader/PSO compile or GPU hiccups (>250 ms), returning `E_NOTIMPL` violates D3D12 spec (NULL event means "block synchronously until `GetCompletedValue() >= value`").
  - VODKA `vodka-main/crates/larp-gpu/src/fence.rs:250-448`:
    - `FenceRef` (`L250-271`): lightweight `AddRef`/`Release` RAII wrapper (`Send + Sync`, `Clone`).
    - `rewind_seq` + `ThreadSlot` (`L287-448`): collects due event handles under the lock, drops `fence.waiters`, then calls `SetEvent` lock-free; uses a `Condvar` wait loop (no arbitrary 250 ms `E_NOTIMPL` failure) for `hEvent == NULL`.
- **25 ms `WaitOnAddress` safety-net (`LARP_OPT_FENCE_WAIT`):**
  - Lives in `vodka-main/apps/larp/src/hooks.rs:26-143`: detours a hardcoded retail RVA of the title's busy-wait fence polling loop to do 64 `spin_loop`s then `WaitOnAddress(addr, &observed, 8, 25)` (25 ms safety-net timeout).
  - Checked `crates/victory-game/` & `apps/victory/`: VIctory has no `fence_wait` detour (only `victory-game/src/prompts/hook.rs`). Because VIctory already fires `WakeByAddressAll` on every fence advance, this hook is optional/P2 and only applies to builds with a verified RVA table entry (must guard by build fingerprint/signature, never hardcode a blind RVA).

#### Win10 / Gotchas
- `WaitOnAddress` / `WakeByAddressAll` (`API-MS-Win-Core-Synch-l1-2-0.dll` / `synchronization.lib`) are Win8+ — 100% native on Windows 10.
- Do **not** regress VIctory's `ID3D12Fence1` QI support (`5 GUIDs`) when touching `fence.rs`.

#### Implementation Recipe
1. **(P0) `FenceRef` (`crates/victory-gpu/src/fence.rs`):** Add `pub(crate) struct FenceRef(This)` that calls `add_ref` on `new`/`clone` and `release` on `Drop`, with `unsafe impl Send/Sync`. Replace raw `usize` with `FenceRef` in:
   - `crates/victory-gpu/src/queue.rs`: `Held::Wait(FenceRef, u64)`, `Held::Signal(FenceRef, u64)`
   - `crates/victory-gpu/src/queue/behind.rs`: `Job::Wait(FenceRef, u64)`, `Job::Signal(FenceRef, u64)`, `Job::Joined(..., Vec<(FenceRef, u64)>)`, `Ask::Wait(FenceRef, u64)`
   - `crates/victory-gpu/src/host.rs`: `Late::Signal(FenceRef, u64)`
2. **(P0) `queue::release` (`crates/victory-gpu/src/queue.rs:566-573`):** Remove the queue from `WAITING` under lock (and serialize with `release_held`) **before** freeing `Queue` and dropping its `Held` entries.
3. **(P2) `fence.rs` unlocked `SetEvent` + NULL-event wait:** Drain due event handles into a stack/small `Vec` under `fence.waiters`, unlock, then call `SetEvent`. Replace the 250 ms `E_NOTIMPL` path on `event.is_null()` with a `Condvar` (or `WaitOnAddress` 25 ms loop checking device-removed / process shutdown) so long frames never spuriously fail with `E_NOTIMPL`.

---

### V1.3 — True Async Compute Queue (`queues.rs`, `host/copy_stream.rs`, `LARP_ASYNC_COMPUTE`)

- **Verdict:** **`SKIP`** for True Async Compute (`queues.rs` — **XL** rewrite, high regression risk) · **`NEW`** (**P3**, Effort **S**) optional for `copy_stream.rs` disjoint upload fast-path
- **Cache Impact:** None (0%)
- **Target Files:** None (`queues.rs`); optionally `crates/victory-gpu/src/host/send.rs` (`copy_stream.rs`)

#### Code-Level Evidence
- **What VODKA does (`vodka-main/crates/larp-gpu/src/queues.rs`, `barriers.rs:1317-1435`):**
  - Maintains two host queues (`DIRECT` + `COMPUTE`), dual command allocators/lists (`D3D12_COMMAND_LIST_TYPE_COMPUTE`), compute-legal state/barrier sanitization (`barriers.rs:1317-1435` stripping pixel/RTV/DSV barrier states), and 6-category cross-queue hazard fence tracking (`WHY_TITLE`, `WHY_SHARED`, `WHY_SEND`, `WHY_UNTOLD`, `WHY_SETUP`, `WHY_FETCH`).
- **What VIctory currently has:**
  - Single host `DIRECT` queue (`crates/victory-gpu/src/host.rs`) plus dedicated `COPY` queues in `Aside` (`host.rs:384`) and `texture/ahead.rs:408`.
  - Crucially, VIctory already eliminates cross-queue **CPU** fence stalls on the single queue via `VICTORY_LATE_FENCE_WAIT=1` (`late_signal_met` + `CROSS_QUEUE_BARRIER` in `crates/victory-gpu/src/host.rs:6286-6327`) and runs submission asynchronously via `queue/behind.rs` + `host/card_steps.rs` + `host/send.rs` scatter compute shader.
- **Why `queues.rs` is `SKIP`:**
  - Splitting VIctory's `host.rs`, `queue/behind.rs`, `host/card_steps.rs`, `host/send.rs`, and Enhanced Barrier narrowing (`list.rs:2820-2870`) into dual `DIRECT`+`COMPUTE` queues is an **XL** invasive rewrite touching thousands of lines with severe TDR/synchronization hazard risk (especially on RTX 4080 Super where NVIDIA's hardware scheduler already has minimal async compute gain compared to RDNA, and a single missed cross-queue barrier causes silent corruption or TDR).
- **What `vodka-main/crates/larp-gpu/src/host/copy_stream.rs` (174 lines) ACTUALLY is:**
  - Despite being grouped with V1.3, `copy_stream.rs` is **not** async compute — it is an O(N) disjoint-upload fast path bypassing O(N log N) interval-splitting (`copy_spans`) when uploaded buffer spans don't overlap.
  - Low priority (**P3**) because VIctory already has `VICTORY_SEND_OWN` compute-scatter uploads (`crates/victory-gpu/src/host/send.rs`), though worth keeping in mind if upload-span sorting ever shows up in a CPU profile.

---

### V1.4 — Split `sendprep` Submissions (`host/sendprep.rs`, `LARP_SEND_AS_PREPARED`)

- **Verdict:** **`SKIP`** (**P3**, Effort **L**)
- **Cache Impact:** None (0%)
- **Target Files:** None

#### Code-Level Evidence
- **VODKA (`vodka-main/crates/larp-gpu/src/host/sendprep.rs`, 756 lines; `queue.rs:237, 271`):**
  - Splits large multi-list submissions into sub-batches, calling `ExecuteCommandLists` for already-prepared lists while CPU shadow upload preparation runs for later lists.
  - **Crucial finding in `vodka-main/crates/larp-gpu/src/queue.rs:237, 271`:** Even in VODKA itself, `sendprep` is **bypassed** whenever `LARP_SUBMIT_AHEAD` (async submission thread) is enabled — it only runs on VODKA's synchronous submit path!
- **VIctory (`crates/victory-gpu/src/queue/behind.rs`, `host.rs:6180-6226`, `host/send.rs`, `host/card_steps.rs`):**
  - VIctory already runs `VICTORY_ASYNC_SUBMIT=1` (`victory-submit` thread in `queue/behind.rs`), joins contiguous small submissions (`VICTORY_JOIN_PARTS`, `host.rs:6180-6226`), coalesces shadow scatter uploads via GPU compute (`host/send.rs`), and batches card steps (`host/card_steps.rs`).
  - Splitting inside `victory-submit` would fight `Job::Joined`, `refresh_front`, and `card_steps` batching for minimal/negative ROI. **`SKIP`.**

---

### V1.5 — NVIDIA DXCache Working-Set Trimmer (`drivercache.rs`, `LARP_DRIVER_CACHE_TRIM`)

- **Verdict:** **`NEW`** (**P2**, Effort **S** — ~330 lines)
- **Cache Impact:** None (0% — does NOT modify or delete DXCache files on disk; only releases clean file-backed pages from process Working Set to the OS Standby List)
- **Target Files:** `crates/victory-gpu/src/drivercache.rs` (new), `crates/victory-gpu/src/lib.rs`, `crates/victory-gpu/src/host.rs`

#### Code-Level Evidence
- **VIctory:** Checked entire `crates/victory-gpu/` — **no DXCache trimmer exists**. The only `VirtualUnlock` call is in `crates/victory-gpu/src/pipeline/library.rs:458`, which only trims VIctory's own pipeline library mapping, NOT NVIDIA's `DXCache\*.bin` mappings (`%LOCALAPPDATA%\NVIDIA\DXCache`).
- **VODKA (`vodka-main/crates/larp-gpu/src/drivercache.rs`, 333 lines):**
  - Spawns one `THREAD_PRIORITY_IDLE` background thread that runs **5 passes at 60-second intervals**, then terminates cleanly (`L65-110`).
  - Walks user-mode VA space using `VirtualQuery` with an O(log N) galloping + binary-search `skip_allocation` helper (`L150-210`) so scanning the full address space takes `<50 ms`.
  - Identifies read-only `MEM_MAPPED` views backed by `\NVIDIA\DXCache\` (or AMD `DxCache`) via `K32GetMappedFileNameW` (`L215-260`).
  - Unlocks pages in **64 MiB chunks with 2 ms sleep pacing** (`L265-320`), re-verifying `still_view` + `mapped_path` before every chunk so concurrent unmap/remap by `nvwgf2umx.dll` cannot touch a reused allocation.
  - Calling `VirtualUnlock` on unlocked clean file-backed pages is Microsoft's documented mechanism to move them out of the process Working Set into the Standby List (zero disk I/O if re-touched before OS eviction; saves ~2–3 GB RSS on NVIDIA drivers).

#### Win10 / Pareto Residency / Hardware Notes
- **Windows 10:** 100% Win10-safe (`VirtualQuery`, `K32GetMappedFileNameW`, `VirtualUnlock`, `SetThreadPriority(THREAD_PRIORITY_IDLE)` are all Vista/Win7+ Win32 APIs).
- **64 GB RAM / RTX 4080 Super:** Less critical for avoiding OOM on 64 GB, but still valuable RAM hygiene (reduces process working set by 2–3 GB and prevents bloat on 16–32 GB tester rigs) with virtually zero CPU cost (<50 ms × 5 passes at idle priority).
- **Pareto Residency:** Zero interaction — only touches `MEM_MAPPED` read-only driver cache views outside title/D3D12 VA ranges.

#### Implementation Recipe
1. Create `crates/victory-gpu/src/drivercache.rs` modeled cleanly on `vodka-main/crates/larp-gpu/src/drivercache.rs` (rename env toggle to `VICTORY_DRIVER_CACHE_TRIM`, default on when `!= "0"`).
2. Kick off `drivercache::start()` once after host D3D12 device/pipeline creation in `crates/victory-gpu/src/host.rs` (only on Windows).
3. Keep the `still_view` + `mapped_path` re-check before every 64 MiB chunk and the 5-pass finite lifetime.

---

### V1.6 — Non-Blocking `sweepfree` (`host/sweepfree.rs`) + `cardwait` (`host/cardwait.rs`)

- **Verdict:** **`COMPLEMENTARY`**
  - `sweepfree`: **`OURS-BETTER`** / **`EQUIVALENT`** (**`SKIP`** — DO NOT port!)
  - `cardwait`: **`NEW`** (**P1**, Effort **S** — ~90 lines)
- **Cache Impact:** None (0%)
- **Target Files:** `crates/victory-gpu/src/host/cardwait.rs` (new), `crates/victory-gpu/src/host.rs`

#### Code-Level Evidence
- **Why `sweepfree` is `OURS-BETTER` (DO NOT REGRESS):**
  - `crates/victory-gpu/src/host.rs:9904-9914`: VIctory's `sweep()` ALREADY runs non-blockingly without calling `self.settle()`.
  - `crates/victory-gpu/src/host.rs:686-727, 818-975`: VIctory ALREADY implements `bury_lag()` (`VICTORY_BURY_LAG`, default 64 fences / 16 on constrained RAM) across ALL `retire*()` paths AND offloads COM object drops to a dedicated below-normal `victory-bury` reaper thread with `REAPER_BYTE_BUDGET = 64 MiB` (`VICTORY_OPT_RELEASE_HELD`).
  - Porting VODKA's `host/sweepfree.rs` would duplicate or regress our superior bounded-budget reaper.
- **Why `cardwait` is `NEW` (P1):**
  - Inspected ALL `WaitForSingleObject` call sites in `crates/victory-gpu/src/host.rs`: **all 10 GPU fence waits** (`L407`, `L1443`, `L6503`, `L8750`, `L8765`, `L9087`, `L9253`, `L9608`, `L10423`, `L17510`) call `WaitForSingleObject(event, INFINITE)`!
  - If the GPU hangs or hits TDR (especially on Windows 10 where TDR recovery can leave an event unsignaled or hang the waiting thread before the title's own watchdog kills the process), VIctory hangs indefinitely without calling `GetDeviceRemovedReason()` or writing a `tdr.rs` diagnostic report!
  - **VODKA (`vodka-main/crates/larp-gpu/src/host/cardwait.rs`, 89 lines):**
    - Loops `WaitForSingleObject(event, 1000)` (1-second slices).
    - On each `WAIT_TIMEOUT`, checks `device.GetDeviceRemovedReason()` — if failed (`!= S_OK`), immediately aborts the wait and triggers TDR reporting!
    - At `>= 5 s`, invokes `on_slow` callback (logs warning + diagnostics).
    - At `>= bound` (`LARP_CARD_WAIT_BOUND_S`, default `30 s`), fails cleanly instead of deadlocking forever.

#### Win10 / Gotchas
- `WaitForSingleObject` + `ID3D12Device::GetDeviceRemovedReason` are core Win10 D3D12 APIs.
- Make sure `cardwait` integrates directly with our existing `crates/victory-gpu/src/tdr.rs` crash/TDR reporter when `GetDeviceRemovedReason()` returns an error or the 30 s bound expires.
- Watch out for long PSO warm/compile waits: `cardwait` only wraps **host GPU fence** waits (not CPU PSO worker waits), so 30 s is generous for any real frame (Windows TDR itself is 2 s by default). Allow `VICTORY_CARD_WAIT_BOUND_S=0` to disable the hard bound for GPU capture tools (PIX/RenderDoc).

#### Implementation Recipe
1. Create `crates/victory-gpu/src/host/cardwait.rs` (~90 lines) exposing `pub(crate) fn wait(event: HANDLE, device: &ID3D12Device, label: &str, on_slow: impl FnOnce()) -> CardWaitResult` with 1 s `WaitForSingleObject` slices, `GetDeviceRemovedReason()` poll per slice, 5 s slow-wait log, and configurable `VICTORY_CARD_WAIT_BOUND_S` (default 30 s; `0` = unbounded).
2. Replace the 10 `WaitForSingleObject(..., INFINITE)` GPU fence waits in `crates/victory-gpu/src/host.rs` (`L407, 1443, 6503, 8750, 8765, 9087, 9253, 9608, 10423, 17510`) with `cardwait::wait(...)` wired into `crate::tdr::report(...)` on device removal or bound expiry.

---

### V1.7 — `watch.rs` & `shadow/` (`cold_skip.rs`, `objdirect.rs`, 64-way Striping, 4 KiB Dirty Tracking)

- **Verdict:** **`OURS-BETTER`** (**`SKIP`** — DO NOT TOUCH / DO NOT REGRESS!)
- **Cache Impact:** None (0%)
- **Target Files:** None

#### Code-Level Evidence (VIctory is Strictly Ahead Across Every Metric)
Comparing `crates/victory-gpu/src/watch.rs` (412 KB / 9,993 lines) + `shadow.rs` (9,615 lines) + `land.rs` + `titlewrite.rs` vs `vodka-main/crates/larp-gpu/src/watch.rs` (155 KB) + `shadow/{cold_skip.rs, objdirect.rs}`:

1. **64-Way Lock Striping + Lock-Free Shard Skip:**
   - VIctory `watch.rs:108-267` ALREADY has `Notes::shards: [RwLock<Shard>; 64]`, PLUS lock-free `max_written: [AtomicU64; 64]` to skip untouched shards without even taking a read lock, PLUS O(1) `written_fast: HashMap` fast-path for `<= 4` pages!
2. **Two-Level Lock-Free Published Bitmap:**
   - VIctory `watch.rs:3136, 3326` ALREADY implements two-level lock-free `PUBLISHED: Bits`.
3. **4 KiB Sub-Page Dirty Tracking (`VICTORY_PAGE_PARTS`, default ON):**
   - VIctory `watch.rs:54-103` tracks exact per-subpage timestamps in `[u64; 16]` per 64 KiB page — **strictly more accurate** than VODKA's approximate `(last_ask, prev_ask, u16)` 2-epoch mask!
4. **Dirty-Range Upload (`copy_stale` vs VODKA's `cold_skip.rs`):**
   - VODKA `shadow/cold_skip.rs` scans a 2 MiB coarse bitmap in O(pages / 32) time.
   - VIctory `shadow.rs:6162-6195` uses `range_since` + `partition_point` to iterate ONLY dirty pages in **O(dirty_pages)** whenever `copied.zeros == 0 || floor != 0` — strictly faster than 2 MiB `cold_skip`!
5. **Additional VIctory-Only Wins Missing in VODKA:**
   - `VICTORY_VIEW_GUARD` (multi-view physical alias protection), `keep_refusals()` + `NEAR` bitmap, `kernel_written_by_reservation`, selective `reset_found`, `DIFF_CHUNK = 32`, multi-threaded `land.rs`, `titlewrite.rs`.
6. **Why `objdirect.rs` is `SKIP`:**
   - `vodka-main/crates/larp-gpu/src/shadow/objdirect.rs` is tightly coupled to VODKA's `bufobj` + `heapfeed` WC card-memory architecture (and is opt-in / OFF by default even in VODKA). Incompatible with VIctory's shadow+scatter pipeline and unnecessary given `host/send.rs`.

---

### V1.8 — Descriptor & Heap Engine (`remake`, `#1836` Heap Eviction, `byteviews`, `heapfeed/direct.rs`, `descriptor/stage.rs`)

- **Verdict:** **`COMPLEMENTARY`**
  - `remake` on placed SRV/UAV + `#1836` `HostHeap` eviction: **`VODKA-BETTER`** (**P1** correctness bugfixes, Effort **S**)
  - `byteviews.rs` & `descriptor/host/stripes.rs`: **`OURS-BETTER`** (**DO NOT REGRESS**)
  - `heapfeed/direct.rs` & `descriptor/stage.rs`: **`SKIP`**
- **Cache Impact:** None (0%)
- **Target Files:** `crates/victory-gpu/src/descriptor.rs`, `crates/victory-gpu/src/descriptor/host.rs`, `crates/victory-gpu/src/memory.rs`

#### Code-Level Evidence
- **P1 BUG #1 — Missing `remake` on placed view create (stale/black textures):**
  - In `crates/victory-gpu/src/descriptor.rs:2000-2022`, `create_placed_srv` / `create_placed_uav` call `normal_placed(...)` then `record(...)` -> `mirror(...)` -> `host.mirror(index, handle, false)`.
  - In `crates/victory-gpu/src/descriptor/host.rs:6055-6058`, `host.mirror(..., force=false)` early-returns if `self.quick[index] == key`!
  - If the title places a new texture at the **same** GPU virtual address with the same normalized descriptor words (common during texture streaming/re-aliasing after a texture was freed/nulled), `self.quick[index] == key` skips re-creating the host SRV/UAV -> descriptor slot stays bound to the old/null resource (black squares / missing textures!).
  - **VODKA (`vodka-main/crates/larp-gpu/src/descriptor.rs:208-231, 303-305, 1877-1883`):** Uses `with_host_or_pending` + `remake(handle)` (`force = true` / invalidates `quick[index]`) on placed view creation so the host view is guaranteed to be recreated for the new resource.
- **P1 BUG #2 — `#1836` Stale `HostHeap` pointer in `memory::heaps` on `Heap::drop`:**
  - `crates/victory-gpu/src/memory.rs:1368-1385` caches per-heap by-address UAV runs in `m.heaps: HashMap<usize, (u32, u32)>` keyed by **`std::ptr::from_ref(heap) as usize`** (raw `HostHeap` address!).
  - `crates/victory-gpu/src/descriptor.rs:996-1002` `impl Drop for Heap` ONLY removes the heap from `SHADER_HEAPS` and **never evicts** the dropped `HostHeap` pointer from `memory::heaps`!
  - With `mimalloc` slab reuse, a newly allocated `HostHeap` at the same address hits the stale `(base, made)` entry in `m.heaps`, skips allocating `COPIES + 1` dynamic slots and skips creating the raw UAVs, causing shaders reading by-address memory to sample garbage/null slots!
  - (Verified `crates/victory-gpu/src/draw.rs:7425-7442` `SharedTables` keys by `(title_heap, host_heap_id: u64, ...)` where `id` is monotonic — `SharedTables` is already safe from pointer reuse!)
- **DO NOT REGRESS (where VIctory is `OURS-BETTER`):**
  - `crates/victory-gpu/src/byteviews.rs`: VIctory already has full byte-view support with `VICTORY_BYTE_VIEWS=0` toggle + GPU unit tests (`OURS-BETTER`).
  - `crates/victory-gpu/src/descriptor/host/stripes.rs`: VIctory supports up to **16,384 cache-line-padded stripes** (`VICTORY_DESCRIPTOR_STRIPES`), plus `repoint.rs`, `VICTORY_THIN_VIEWS`, and per-list lock-free dynamic slot bump slabs (`draw.rs:848-900`).
- **Why `heapfeed/direct.rs` & `descriptor/stage.rs` are `SKIP`:**
  - `vodka-main/crates/larp-gpu/src/heapfeed/direct.rs` requires **Windows 11 24H2 / WDDM 3.2 `GPUUploadHeapSupported`** (unsupported on Windows 10!) and VODKA's `heapfeed.rs` architecture.
  - `vodka-main/crates/larp-gpu/src/descriptor/stage.rs` (3,129 lines) is deeply coupled to VODKA's `table_lists` / `heapfeed` / `texevents` architecture.

#### Implementation Recipe
1. **Fix `remake` (`crates/victory-gpu/src/descriptor.rs` + `descriptor/host.rs`):**
   - Add `HostHeap::remake(&self, index: u32, handle: u64)` (calls `mirror_inner(..., true)` or invalidates `self.quick[index]` before mirroring).
   - Add `Heap::with_host_or_pending` / `remake(handle)` and invoke it in `create_placed_srv` and `create_placed_uav` (`descriptor.rs:2000-2022`) instead of plain `record()`/`mirror()`.
2. **Fix `#1836` heap eviction (`crates/victory-gpu/src/memory.rs` + `descriptor/host.rs`):**
   - Add `pub(crate) fn forget_heap(host: &crate::descriptor::host::HostHeap)` in `crates/victory-gpu/src/memory.rs` that removes `std::ptr::from_ref(host) as usize` from `MEMORY`'s `m.heaps` map.
   - Call `crate::memory::forget_heap(self)` in `impl Drop for HostHeap` (`crates/victory-gpu/src/descriptor/host.rs`) so **every** dropped `HostHeap` is evicted regardless of drop path.

---

### V1.9 — Texture Streaming, Mips, `detile_gpu.rs`, Zoom-Stutter, `alias_overlap_limit`, `placeline`, `LARP_FILLED_LEVELS`

- **Verdict:** **`COMPLEMENTARY`**
  - `#3635` multi-threaded row-band CPU detile (`>= 16 MiB` mips): **`NEW`** (**P1/P2**, Effort **S** — ~70 lines)
  - `gpudetile.rs`, `tiles.rs`/`tilepool.rs`, `texture/ahead.rs`, Pareto Residency (`residency.rs` + `residency_priority.rs`): **`OURS-BETTER`** (**DO NOT REGRESS**)
  - `texevents.rs`, `mips.rs`, `pager.rs`, `poolheap.rs`, `placeline.rs`, `LARP_FILLED_LEVELS`, `alias_overlap_limit`: **`SKIP`** (VODKA-hook-specific architecture)
- **Cache Impact:** None (0%)
- **Target Files:** `crates/victory-formats/src/texture.rs`

#### Code-Level Evidence
- **Fundamental Architectural Divergence (Why VIctory is Ahead on Residency & Tiling):**
  - VIctory implements native **`CopyPageMappingsBatchX`** (`crates/victory-gpu/src/queue.rs:1275`), `tiles.rs` + `tilepool.rs` (including `tiles::show_from` mip clamping), `texture/ahead.rs` (dedicated COPY queue + contention admission), and **Pareto Residency** (`crates/victory-gpu/src/residency.rs` `commit_growth` budget + `residency_priority.rs` 4-tier WDDM residency priorities).
  - VODKA does **NOT** implement `CopyPageMappingsBatchX` (`vodka-main/crates/larp-gpu/src/queue.rs:1282` is stubbed/different) and instead binary-hooks the retail engine's internal texture streamer (`texevents.rs`, `mips.rs`, `pager.rs`, `poolheap.rs`, `cardmem/placeline.rs`, `texlevels.rs`).
  - Therefore VODKA's `#2411` 3977 MB pool restore (VIctory never shrank it), `LARP_FILLED_LEVELS`, `LARP_COMPACT_TEXTURES`, `LARP_ALIAS_OVERLAP_LIMIT`, and `cardmem/placeline.rs` are **not applicable** to VIctory (`SKIP`).
- **GPU Detile Comparison (`OURS-BETTER`):**
  - VIctory's `crates/victory-gpu/src/gpudetile.rs` (814 lines) is **more general** than VODKA's `detile_gpu.rs`: supports 1/2/4/8/16-byte elements, 2D/Array/3D textures, mip tails, linear + thin + thick swizzles, held-levels mask, and `SPARE_LINEAR` staging pool trimmed under memory pressure.
- **Portable Win (`NEW` — `#3635` Multi-Threaded Row-Band CPU Detile):**
  - Checked `crates/victory-formats/src/texture.rs:1249-1259`: `Layout::detile` calls single-threaded `self.walk::<true>(...)` regardless of mip size!
  - Whenever CPU detile runs (fallback formats, initial boot, or `VICTORY_GPU_DETILE=0`), a single 4K/8K BC7/RGBA mip (`>= 16 MiB`) stalls one thread for 15–40 ms (zoom/LOD-in stutter!).
  - **VODKA (`vodka-main/crates/larp-formats/src/texture.rs:939-1005`):** For single-slice 2D mips whose linear size is `>= 16 MiB` (and non-XOR, non-tail, `height >= 64`), splits `linear` via `chunks_mut` along swizzle-block-aligned row bands and detiles in parallel using `std::thread::scope` gated by a global atomic `DETILE_HELPERS` budget (max 3 extra helpers, so 4 threads total — zero oversubscription on 7800X3D's 8C/16T!).

#### Win10 / Pareto Residency Notes
- Pure safe Rust `std::thread::scope` in `victory-formats` (no platform APIs, no Pareto Residency interaction, zero external crates).

#### Implementation Recipe (`crates/victory-formats/src/texture.rs`)
1. Add a static `DETILE_HELPERS: AtomicUsize` budget (cap `3` concurrent helper threads across all simultaneous detiles, mirroring `vodka-main/crates/larp-formats/src/texture.rs:939-1005`).
2. Inside `Layout::detile` (`crates/victory-formats/src/texture.rs:1249-1259`), when `self.desc.dimension != Dimension::Tex3d`, `self.xor.is_none()`, `m.tail.is_none()`, `self.desc.samples == 1`, `row_pitch * m.height >= 16 << 20`, and `m.height >= 64`:
   - Acquire up to `3` helper slots from `DETILE_HELPERS` (with RAII guard releasing on drop/panic).
   - Partition `0..m.height` into `workers` row bands aligned to `self.block[1]` (swizzle block height) and split `linear` with `chunks_mut(band_rows * row_pitch)`.
   - Run `self.detile_rect(tiled, &band_rect, band_slice, row_pitch, depth_pitch)` in `std::thread::scope` (adjusting `y` offset into the band slice).
3. Add a unit test verifying bit-exact equivalence against single-threaded `walk::<true>` on a 16+ MiB synthetic texture.

---

### V1.10 — PSO Compilation (`cullfirst.rs`, `samplers.rs`, `manifest.rs`, `DROP_DXIL`, EcoQoS, Headroom Guard, `BG_ECORES`)

- **Verdict:** **`COMPLEMENTARY`**
  - `cullfirst.rs`: **`NEW`** (**P1**, Effort **S** — ~115 lines)
  - `pipeline/samplers.rs`, `pipeline/journal.rs`, `pipeline/known.rs`, `victory warm`: **`OURS-BETTER`** (**DO NOT REGRESS**)
  - `pipeline/manifest.rs`, `VICTORY_DROP_DXIL`, RAM/commit headroom guard, process EcoQoS opt-out: **`EQUIVALENT`**
  - `LARP_BG_ECORES`: **`SKIP`** (no-op on Ryzen 7800X3D; low-priority P3 for hybrid Intel CPUs)
- **Cache Impact:** **0%** (does not alter shader IR, DXIL, root signature, or PSO cache keys!)
- **Target Files:** `crates/victory-gpu/src/pipeline/cullfirst.rs` (new), `crates/victory-gpu/src/pipeline/make.rs`

#### Code-Level Evidence
- **NEW P1 Win — `cullfirst.rs` (112 lines in `vodka-main/crates/larp-gpu/src/cullfirst.rs`):**
  - Checked `crates/victory-gpu/src/pipeline/make.rs:115-117`: VIctory's `required_initialization` ONLY compiles `CS_ComputeBlendshapeMappings` synchronously before returning!
  - All GPU-driven culling / HiZ / visibility compute shaders (`DepthPyramid`, `HiZ`, `BatchCull`, `CullMeshlets`, `CS_Visibility`, `CullMaskPass`, etc.) compile asynchronously and drop dispatches until ready — causing visible **flickering/vanishing trees, buildings, and objects** while the PSO cache warms!
  - VODKA's `cullfirst.rs` matches culling shader names (`is_cull_shader`) and forces synchronous compilation / priority dispatch (`LARP_CULL_FIRST`, default ON) so GPU culling never silently drops draws.
- **DO NOT REGRESS — Where VIctory is Already Better or Equal:**
  - **`pipeline/samplers.rs` (`OURS-BETTER`):** VIctory dynamically parses `static-samplers.txt` with `share_mode(0)`, checks `AnisoFilterWithPointMipSupported`, and supports 28+ samplers — strictly better than VODKA's hardcoded 27-sampler table!
  - **`pipeline/manifest.rs` (`EQUIVALENT`):** VIctory already has `VICMAN01` manifest (`crates/victory-gpu/src/pipeline/manifest.rs`) with full invalidation tracking.
  - **`VICTORY_DROP_DXIL` (`EQUIVALENT`):** Already implemented at `crates/victory-gpu/src/pipeline/host.rs:524-528` (`shaders.iter().for_each(|s| s.let_dxil_go())`).
  - **RAM/Commit Headroom Guard (`EQUIVALENT`):** Already implemented at `crates/victory-gpu/src/pipeline/make.rs:2136` (`drawn_commit_headroom_low`, 4 GiB floor) + RAM-scaled worker caps (`memory_cap`: 16 workers on 64 GB RAM, `L1574-1599`).
  - **Process EcoQoS Opt-Out (`EQUIVALENT` & Win10-safe):** Already implemented in `crates/victory-hle/src/runtime.rs:264-277` (`SetProcessInformation(ProcessPowerThrottling)` clearing `PROCESS_POWER_THROTTLING_EXECUTION_SPEED`, safely ignoring errors on older Win10 builds).
  - **`pipeline/journal.rs`, `pipeline/known.rs`, `apps/victory/src/warm.rs` (`OURS-BETTER`):** VIctory has full pipeline journaling, known-PSO tracking, and offline `victory warm`.
- **Why `LARP_BG_ECORES` (`vodka-main/crates/larp-hle/src/modules/placement.rs:277-335`) is `SKIP`:**
  - `spare_cores` explicitly returns `0` when all cores have equal efficiency class (homogenous AMD Ryzen 7 7800X3D has 0 E-cores). Low priority unless optimizing specifically for Intel 12th–14th Gen hybrid laptops/desktops.

#### Implementation Recipe
1. Create `crates/victory-gpu/src/pipeline/cullfirst.rs` (~110 lines, toggle `VICTORY_CULL_FIRST`, default ON) classifying GPU-driven culling / HiZ / visibility compute shaders (by shader name/debug label matching `vodka-main/crates/larp-gpu/src/cullfirst.rs`).
2. Wire `cullfirst::must_compile_now(&shaders)` into `crates/victory-gpu/src/pipeline/make.rs` alongside `required_initialization` (`L115-117`) so those culling compute PSOs either jump to the front of the queue or compile synchronously before their first dispatch (never dropped as "not ready yet").

---

### V1.11 — Frame Pacing (`frame.rs`), MMCSS, `safecopy.rs` AVX2, `mimalloc`, Fat LTO, `slotfree`, `arena_keep`, `subrender`, D3D12MA

- **Verdict:** **`COMPLEMENTARY`**
  - `frame.rs` 1.5 ms spin-sleep tail: **`NEW`** (**P1**, Effort **S** — ~30 lines)
  - `mimalloc` commit/purge tuning (`PURGE_DELAY=200`, `PAGE_COMMIT_ON_DEMAND=1`): **`NEW`** (**P2**, Effort **S** — ~15 lines)
  - Fat LTO + `codegen-units = 1` + `mimalloc` allocator: **`OURS-BETTER`** (**ALREADY IN VICTORY — DO NOT REGRESS**)
  - `safecopy.rs`: **`OURS-BETTER`** / **`EQUIVALENT`** (optional **P3** benchmark of 128B AVX2 medium-copy vs `rep movsb`)
  - MMCSS `"Games"`, `slotfree.rs`, `arena_keep`, `subrender.rs`, D3D12MA `_DISABLE_CONSTEXPR_MUTEX_CONSTRUCTOR`: **`SKIP`**
- **Cache Impact:** None (0%)
- **Target Files:** `crates/victory-gpu/src/frame.rs`, `crates/victory-gpu/src/heap.rs`

#### Code-Level Evidence
1. **`frame.rs` Spin-Sleep Tail (`NEW`, P1, Effort S):**
   - **VIctory (`crates/victory-gpu/src/frame.rs:203, 207`):** Uses plain `std::thread::sleep(wait)`. Even with `timeBeginPeriod(1)`, Windows 10 `Sleep` overshoots by 0.5–1.5 ms, causing visible micro-stutter whenever an FPS cap is active (e.g., 60/90/120 FPS).
   - **VODKA (`vodka-main/crates/larp-gpu/src/frame.rs:30-61`):** `sleep_then_spin(deadline)` sleeps via `std::thread::sleep(rem - 1.5 ms)` when `rem > 1.5 ms`, then spins with `std::hint::spin_loop()` for the final `1.5 ms` until `Instant::now() >= deadline`. Zero overhead when uncapped (`wait == 0`), sub-0.05 ms frame-time accuracy when capped!
2. **MMCSS `"Games"` (`avrt.dll`) (`SKIP`):**
   - Checked `vodka-main/crates/larp-gpu/src/host.rs:5937-5986`: VODKA's own code comments explicitly warn that MMCSS `"Games"` caused **priority inversions** and therefore leaves `LARP_MMCSS_RELAY=1` **OFF by default**, using plain `THREAD_PRIORITY_ABOVE_NORMAL` instead!
   - VIctory already exposes `VICTORY_HELPER_PRIORITY`, `VICTORY_SUBMIT_PRIORITY`, and `VICTORY_SUBMIT_CORE` in `crates/victory-gpu/src/cores.rs`. No need to add MMCSS.
3. **`safecopy.rs` AVX2 (`OURS-BETTER` / `EQUIVALENT`):**
   - Checked `crates/victory-gpu/src/safecopy.rs:1-476`: VIctory ALREADY implements AVX2 `victory_safe_put`, `victory_safe_merge`, `victory_safe_changed`, AVX2 `differ()` (`L353-382`), AND SSE2 32B unrolled small-copy (`< VICTORY_SMALL_COPY`, default `1024 B`, `L448-457`) + `rep movsb` (`victory_safe_copy`).
   - On Ryzen 7800X3D (Zen 4 with FSRM + ERMS), `rep movsb` for `>= 1 KiB` is already hardware-accelerated to near-memory-bandwidth. Only optional **P3** experiment: benchmark VODKA's 128B unrolled AVX2 `vmovdqu` loop for 1–4 KiB copies (no need to rush; do not break our SEH fault-exit IP ranges in `failing_exit`, `L461-476`).
4. **`mimalloc` + Fat LTO (`OURS-BETTER` + P2 `NEW` tuning):**
   - Root `Cargo.toml:48, 97-98` ALREADY has `mimalloc = "0.1.52"`, `lto = "fat"`, AND **`codegen-units = 1`** (VODKA didn't even set `codegen-units = 1`!), plus `crates/victory-gpu/src/heap.rs` supports runtime `VICTORY_ALLOCATOR=system` fallback!
   - **Small P2 `NEW` win:** `apps/victory/src/main.rs:29-34` and `crates/victory-gpu/src/heap.rs` do NOT set mimalloc's purge/commit options. VODKA (`vodka-main/apps/larp/src/main.rs:48-70`) calls `mi_option_set_default(MI_OPTION_PURGE_DELAY = 15, 200)` and `mi_option_set_default(MI_OPTION_PAGE_COMMIT_ON_DEMAND = 40, 1)` (respecting user `MIMALLOC_*` env overrides!) to lower virtual commit charge and return freed pages in 200 ms.
5. **`slotfree.rs`, `arena_keep`, `subrender.rs`, D3D12MA (`SKIP`):**
   - **`slotfree.rs` & `arena_keep` (`pager.rs:504`):** Tied exclusively to VODKA's `desc_view_pool_free` detour and `pager.rs` — not applicable to VIctory.
   - **`subrender.rs` (5 -> 8 title render workers):** Binary-patches ~4,000 instructions at hardcoded RVAs of one specific retail executable AND disables the title's own async compute (`subrender.rs:38`). Unacceptably brittle (`SKIP`).
   - **D3D12MA `_DISABLE_CONSTEXPR_MUTEX_CONSTRUCTOR` + `/EHsc`:** Checked `vodka-main/crates/larp-gpu/build.rs:1-28` vs `crates/victory-gpu/build.rs:1-100` — VODKA vendors C++ `D3D12MemAlloc.cpp` via `cc::Build`; **VIctory is 100% pure Rust with ZERO C++ / ZERO D3D12MA**! Completely N/A (`SKIP`).

#### Implementation Recipe
1. **(P1) `crates/victory-gpu/src/frame.rs` (~30 lines):** Add `fn sleep_until(deadline: Instant)` with a `1_500 µs` (`1.5 ms`) spin tail (`const SPIN_TAIL: Duration = Duration::from_micros(1_500);`): while `now < deadline`, if `rem > SPIN_TAIL`, `std::thread::sleep(rem - SPIN_TAIL)`, else `std::hint::spin_loop()`. Replace the two `std::thread::sleep(wait)` calls at `frame.rs:203, 207`.
2. **(P2) `crates/victory-gpu/src/heap.rs` (~15 lines):** In the Windows mimalloc initialization path (when `VICTORY_ALLOCATOR != "system"`), call `libmimalloc_sys::mi_option_set_default(15, 200)` (`mi_option_purge_delay = 200 ms`) and `mi_option_set_default(40, 1)` (`mi_option_allow_large_os_pages` / verify exact enum constant in our pinned `libmimalloc-sys` version matching `mimalloc = "0.1.52"` before calling — **important gotcha**: use the `libmimalloc_sys::mi_option_*` named constants rather than raw integers `15`/`40`, in case enum discriminants shifted between `libmimalloc-sys` versions!).

---

## Summary of "DO NOT REGRESS" Assets in VIctory
When implementing any of the P0–P2 items above, explicitly preserve these areas where VIctory is already equal or superior to VODKA v0.6.3:
- **`watch.rs` + `shadow.rs` + `land.rs`:** 64-shard `Notes` + lock-free `max_written`, `[u64; 16]` 4 KiB subpage timestamps, O(dirty) `copy_stale`, `PUBLISHED` bitmap, `VICTORY_VIEW_GUARD`.
- **`residency.rs` + `residency_priority.rs` + `tiles.rs` + `tilepool.rs` + `texture/ahead.rs`:** Pareto Residency (`commit_growth` + 4-tier WDDM priority) + native `CopyPageMappingsBatchX` + dedicated COPY queue.
- **`gpudetile.rs`:** General 1/2/4/8/16B 2D/Array/3D GPU detiler with pressure-trimmed `SPARE_LINEAR`.
- **`host.rs` reaper + `queue/behind.rs`:** Non-blocking `sweep()`, `bury_lag()` + 64 MiB-budgeted `victory-bury` thread, async `victory-submit`, `VICTORY_LATE_FENCE_WAIT=1` + `CROSS_QUEUE_BARRIER`.
- **`list/thin.rs` extras:** `VICTORY_THIN_COALESCE`, `VICTORY_THIN_BAKE`, `PackedGroups::Narrow`, `keep_many_on_fast_cores`, `THIN_PROF_BUCKETS`.
- **`pipeline/*`:** Dynamic `samplers.rs` (`static-samplers.txt` + `AnisoFilterWithPointMipSupported`), `journal.rs`, `known.rs`, `manifest.rs`, `VICTORY_DROP_DXIL`, 4 GiB commit guard, `victory warm`, Win10-safe EcoQoS opt-out.
- **`descriptor/*` & `byteviews.rs`:** Up to 16,384 padded stripes (`stripes.rs`), per-list lock-free dynamic slot bump slabs (`draw.rs`), `SharedTables` monotonic heap IDs, `byteviews.rs`.
- **Build & Runtime:** Pure Rust (no C++ / D3D12MA ABI hazards), `mimalloc` + `VICTORY_ALLOCATOR=system` fallback, `lto = "fat"` + `codegen-units = 1`, Agility SDK 620.
