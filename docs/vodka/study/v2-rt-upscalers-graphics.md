# Domain V2 Comparative Code Audit: RT, Upscalers, Graphics & Display (`vodka-main` v0.6.3 vs VIctory `windows10`)

*Ready to save as `docs/vodka/study/v2-rt-upscalers-graphics.md`.*
*Baseline audited: `vodka-main/` (VODKA v0.6.3) vs VIctory (`windows10` branch, `crates/victory-*`, `apps/victory/`), evaluated for **Windows 10 + NVIDIA RTX 4080 Super (16 GiB, Ada SM89)**, external DLL provenance/WinVerifyTrust, C1 descriptor slot safety (`crates/victory-shader/tests/slots.rs`), B1 scoped shader cache keys (`crates/victory-gpu/src/shader_cache.rs`), and `xtask/src/policy.rs` compliance.*

---

## Executive Summary

| Item ID | Feature | Verdict | Priority | Effort | Cache Impact | Target Files in VIctory |
|---|---|---|---|---|---|---|
| **V2.1** | HWRT / DXR 1.1 (`rt.rs`, `dxr.rs`, `bvh.rs`) | **VODKA-BETTER** | **P0** | **M** | None (runtime + `shader_sources.rs`) | `crates/victory-gpu/src/rt.rs`, `crates/victory-gpu/src/shader_sources.rs` |
| **V2.2** | Intel XeSS 3.0.2 SR + XeSS FG (`xess.rs`, `xefg.rs`) | **NEW** | **P3** *(P2 for non-RTX)* | **M** | None | `crates/victory-gpu/src/xess.rs`, `crates/victory-gpu/src/xefg.rs`, `crates/victory-gpu/src/host.rs` |
| **V2.3** | DLSS Ray Reconstruction (`rr.rs`, `rr/*`) | **NEW** | **P1** | **L** | None (runtime + `shader_sources.rs`) | `crates/victory-gpu/src/rr.rs`, `crates/victory-gpu/src/rr/{convert.rs,gbuffer.rs}`, `crates/victory-gpu/src/streamline.rs`, `crates/victory-gpu/src/streamline/abi.rs`, `crates/victory-gpu/src/draw.rs`, `crates/victory-gpu/src/shader_sources.rs` |
| **V2.4** | DLSS / Streamline / DLSS-G / Reflex / MIP Bias / Series S TAAU | **COMPLEMENTARY** | **P0** *(DLSS-G fixes)* / **P1** *(MIP bias, Reflex, VSync)* / **P2** *(UQ, TAAU)* | **M** *(P0: S)* | None | `crates/victory-gpu/src/streamline.rs`, `crates/victory-gpu/src/streamline/plan.rs`, `crates/victory-gpu/src/mip_bias.rs`, `crates/victory-gpu/src/sampler.rs`, `crates/victory-gpu/src/nvapi.rs`, `crates/victory-gpu/src/reflex.rs`, `crates/victory-gpu/src/host.rs`, `apps/victory/src/native_1440p.rs` |
| **V2.5** | HDR-Safe AMD FidelityFX RCAS / CAS Sharpening (`sharpen.rs`) | **NEW** | **P1** | **S** | None (runtime + `shader_sources.rs`) | `crates/victory-gpu/src/sharpen.rs`, `crates/victory-gpu/src/streamline.rs`, `crates/victory-gpu/src/host.rs`, `crates/victory-gpu/src/shader_sources.rs` |
| **V2.6** | Frame Warp / Latewarp (`framewarp.rs`) | **SKIP** | **P3** | **XL** | None | N/A |
| **V2.7** | HDR10 & Borderless/DPI Display Modes (`hdr.rs`, `dxgi.rs`, `lifecycle.rs`, `fsr.rs`) | **COMPLEMENTARY** | **P1** | **S–M** | None | `crates/victory-gpu/src/hdr.rs`, `crates/victory-gpu/src/streamline/fsr.rs`, `crates/victory-gpu/src/host.rs`, `crates/victory-hle/src/modules/lifecycle.rs` |
| **V2.8** | Built-in Ultrawide (`larp-ultrawide`, VI-Ultrawide v0.1.9) | **VODKA-BETTER** | **P1** | **M** | None *(>4096px `tiles.rs` rewrites compute blobs with distinct hashes)* | `crates/victory-ultrawide/` *(new crate)*, `apps/victory/src/run.rs`, `apps/victory/Cargo.toml` |
| **V2.9** | Dynamic Weather Fix (`apps/larp/src/weather.rs`) | **NEW** | **P1** | **S** | None | `apps/victory/src/weather.rs` *(new)*, `crates/victory-game/src/hooks.rs` *(new)*, `apps/victory/src/run.rs` |

### Cross-Cutting Compliance & Platform Notes
- **C1 Descriptor Slot Safety (`crates/victory-shader/tests/slots.rs`):** None of the recommended V2 ports consume any new shader-translator descriptor slots in `ROOT_CBV_SPACE = 1`. Existing RT slots (`t245..=t248`, `u247`, `USER_RTAS = 0x10b..=0x10e`) remain untouched (we explicitly skip `LARP_RT_POSITIONS_MB`'s `u254`/`u245` pool since VIctory has no `shader_replace.rs`).
- **B1 Scoped Cache Keys (`crates/victory-gpu/src/shader_cache.rs`):** Zero shader-cache invalidation across all recommended items. All new compute shaders (`rt.rs` updates, `sharpen.rs`, `rr/convert.rs`) are internal GPU host passes compiled AOT into `crates/victory-gpu/src/shader_sources.rs` via `build.rs`.
- **Policy Compliance (`xtask/src/policy.rs`):** Verified programmatically on every candidate VODKA source file: all files are `.rs` well under `1 MiB`, zero NUL bytes, zero forbidden magics, and max alphanumeric/hex runs are well under `MAX_ENCODED_RUN = 512` (highest is `larp-ultrawide/src/patches.rs` at 122 chars; `weather.rs` at 64 chars; `sharpen.rs`, `mip_bias.rs`, `reflex.rs`, `rr/*`, `xess.rs`, `xefg.rs` all 0 runs >= 64).
- **Windows 10 + RTX 4080 Super Highlights:**
  - `V2.1`'s `LiveSlab` pairs directly with VIctory's existing `Host::mapped_card_buffer` (`crates/victory-gpu/src/host.rs:16704`), which already supports **Windows 10 NVAPI CPU-Visible VRAM (`VICTORY_CVV=1`)** in addition to Win11 `GPU_UPLOAD`!
  - `V2.3` (DLSS RR) can be integrated cleanly through VIctory's existing **Streamline 2.14.16** (`sl.dlss_d.dll` + `nvngx_dlssd.dll`, WinVerifyTrust-verified) rather than writing a parallel raw NGX loader, and RTX 4080 Super's 16 GiB VRAM triggers `RR_PREWARM_SR` automatically.
  - `V2.2` (XeSS FG) is verified in `xefg.rs:436-448` to be **capped at 2x on non-Intel GPUs (including RTX 4080 Super)** by Intel's DLL — so DLSS-G via Streamline remains strictly superior on our target hardware.
  - `V2.6` (Latewarp) depends exclusively on `nvngx_latewarp.dll` (unavailable in public SDK / current Win10 RTX 4080S drivers) and is skipped.

---

## Detailed Technical Audit (V2.1 – V2.9)

### V2.1 — HWRT / DXR 1.1
- **Verdict:** `VODKA-BETTER` | **Priority:** `P0` | **Effort:** `M` | **Cache Impact:** None
- **Files Compared:**
  - VODKA: `vodka-main/crates/larp-gpu/src/rt.rs` (282 KB), `vodka-main/crates/larp-gpu/src/bvh.rs` (338 LOC), `vodka-main/crates/larp-gpu/src/host.rs:11735-11780`, `vodka-main/crates/larp-gpu/src/sparse.rs`
  - VIctory: `crates/victory-gpu/src/rt.rs` (124 KB, 3434 LOC), `crates/victory-gpu/src/dxr.rs` (718 LOC), `crates/victory-gpu/src/bvh.rs` (560 LOC), `crates/victory-gpu/src/port_rt.rs` (287 LOC), `crates/victory-gpu/src/shader_sources.rs:1316-1440`, `crates/victory-gpu/src/host.rs:16690-16780`, `crates/victory-hle/src/modules/xboxbvh.rs` (361 LOC)

#### Already Present in VIctory (No Port Needed)
1. **Oversized BLAS slab backing:** VIctory `rt.rs:811-822` already allocates dedicated heaps when `len > SLAB_OWN` (`if len > SLAB_OWN { len } else { SLAB }`).
2. **Sorted-cursor scan (`#2167`):** VIctory `rt.rs:1968-1978, 2144` already implements `next_indexed` cursor advancement during instance/structure matching.
3. **Title-agnostic BVH lifecycle:** VIctory's `bvh.rs` + `xboxbvh.rs` + `rt.rs` `Slab`/`Lease` with `overlapping_entries` arena eviction works without requiring VODKA's xmem detours (`bvh_alloc`/`bvh_free`), and VIctory also retains `dxr.rs` (software-BVH compacted-size answering) and `port_rt.rs` (CPU-wait reduction for software BVH).

#### Missing Critical Fixes & Optimizations in VIctory (Must Port)
1. **Strip `ALLOW_COMPACTION` on in-place `PERFORM_UPDATE` (P0 — NVIDIA Xid 109 / 10s TDR hang):**
   - VODKA `rt.rs:3606-3611`: `if updating { flags &= !ALLOW_COMPACTION; }` and skips emitting a post-build `COMPACTED_SIZE` query when updating.
   - VIctory `rt.rs:2178-2179`: leaves `ALLOW_COMPACTION` set on updates and emits post-build queries on updates — illegal in D3D12 DXR and known to cause 10-second GPU hangs / TDR on NVIDIA Ada/Blackwell drivers.
2. **Preserve `Structure::compactable` across in-place updates (P0 — cars/props vanishing when shot, `#66`):**
   - VODKA `rt.rs:2965-2967, 3740-3746`: `compactable_after_build(flags, updating, prev_compactable)` keeps `compactable = true` when updating a previously compactable BLAS (even though `ALLOW_COMPACTION` was stripped from the update flags).
   - Without pairing this with Fix #1, an updated BLAS loses `compactable`, causing subsequent `COMPACT` copies to fail (`C_COMPACT_UNFLAGGED`) and fall back to oversized full copies or invalid buffers.
3. **`PERFORM_UPDATE` geometry & flag validation (P0 — larp `#5464`):**
   - VODKA `rt.rs:870-875, 3595-3604, 5870-5904`: stores `build_flags` and a `geom_signature` (geometry count, per-geometry vertex/index counts, formats, flags) on `Structure`, checking `update_compatible(prev, &job)` before permitting `PERFORM_UPDATE` (falling back to a full rebuild on mismatch).
   - VIctory `rt.rs:2173` only checks `s.top == job.top && s.updatable`, allowing illegal D3D12 updates when dynamic mesh topology or flags change.
4. **`PREFER_FAST_TRACE` TLAS-only promotion (P0 — indoor sunlight leak fix + traversal perf):**
   - VODKA `rt.rs:2927-2958, 3002`: `fast_trace_flags(flags, top)` controlled by `LARP_RT_FAST_TRACE` (default `TlasOnly`). Promotes TLAS builds to `PREFER_FAST_TRACE` while leaving BLAS build flags untouched.
   - VIctory `rt.rs:1697` passes title flags verbatim. Promoting TLAS improves RT traversal speed cleanly; promoting BLASes inflates static BLAS memory ~1.47x and caused RT shadow/sunlight leaks indoors when pools overflowed.
5. **`DECODE` bounds checks & `POSITIONS` NaN/Inf/`>1e10` sanitization (P0 — DXR inactive-triangle stability):**
   - VODKA `rt.rs:4591-4635, 4678-4684`: adds `vertex_count` / `ib_bytes` / `id >= blocks` bounds guards in `DECODE`, and in `POSITIONS` rewrites NaN/Inf or `|coord| > 1e10` (`0x501502F9`) to quiet NaN (`0x7FC00000`) so DXR treats corrupted vertices as inactive triangles instead of exploding the BVH AABB.
   - VIctory `rt.rs:2499-2533` (`DECODE`) and `rt.rs:2553-2572` (`POSITIONS`) lack these guards. **Note:** changes must be mirrored byte-for-byte into `crates/victory-gpu/src/shader_sources.rs:1317-1374` (`RT_DECODE`, `RT_POSITIONS`).
6. **`INSTANCES` `Load4` optimization (P1):**
   - VODKA `rt.rs:4729`: single `uint4 entry = table.Load4(16u * lo)` vs VIctory `rt.rs:2608, 2612` issuing two `Load2` calls. Mirror into `shader_sources.rs:1376` (`RT_INSTANCES`).
7. **`BuildBatch` + scoped UAV barriers (P0/P1):**
   - VODKA `rt.rs:3858-3993`: groups builds into `BuildBatch`, tracks per-resource UAV barriers instead of global `uav_barrier_all()`, and explicitly inserts a UAV barrier between BLAS builds and TLAS builds when both occur in the same batch.
   - VIctory `rt.rs:2357-2380` calls `uav_barrier_all()` and inserts **no barrier** between BLAS and TLAS within a single batched build submission.
8. **2 MiB VRAM `LiveSlab` + `LIVE` `RwLock` + pre-clone COM dedup (P1 — strong Win10 + RTX 4080S synergy):**
   - VODKA `rt.rs:1039-1223`: keeps the live BLAS address table in a 2 MiB GPU-mapped bump slab (`LiveSlab`), switches `LIVE` from `Mutex` to `RwLock`, and deduplicates COM resources before cloning.
   - VIctory `rt.rs:566-596, 2082-2089` uses a `Mutex`, clones every COM resource before dedup, and re-copies the entire BLAS table to PCIe upload `l.scratch()` on every TLAS build. On Windows 10 + RTX 4080 Super, VIctory **already has** `Host::mapped_card_buffer(cap, false)` (`crates/victory-gpu/src/host.rs:16704`) supporting both Win11 `GPU_UPLOAD` and Win10 NVAPI CVV (`VICTORY_CVV=1`), making `LiveSlab` directly VRAM-resident on Win10!

#### Deliberately Deferred / Not Needed Now
- **`LARP_RT_POSITIONS_MB` (`TRIANGLES`/`COPY` positions pool, `SLOT_POOL=u254`, `SLOT_INSTANCES=u245`) & `LARP_RT_WHOLE` (`sparse.rs`):** Verified via codebase-wide grep that these are consumed exclusively by `shader_replace.rs` replacement HLSLs (not ported to VIctory and incompatible with asset policy). Skipping preserves 512 MiB VA and avoids C1 slot usage.
- **Cross-queue `note_rt_read` / `note_rt_write` (`vodka host.rs:4597, 11741-11749`):** VIctory currently has no async compute queue (`COMMAND_LIST_TYPE_COMPUTE` is absent in `victory-gpu`). Defer until/if Domain V1 async compute is ported.

#### Implementation Recipe
1. In `crates/victory-gpu/src/rt.rs`:
   - Add `build_flags: u32` and `geom_sig: u64` (FNV/SipHash of geometry count + per-geom vertex/index count + formats/flags) to `Structure`; gate `PERFORM_UPDATE` on `update_compatible()`.
   - Add `fast_trace_flags()` (`VICTORY_RT_FAST_TRACE`, default `TlasOnly`), strip `ALLOW_COMPACTION` when `updating == true`, skip post-build `COMPACTED_SIZE` query on updates, and compute `compactable_after_build(flags, updating, prev_compactable)`.
   - Split `BuildBatch` so BLAS builds flush with a scoped UAV barrier before any TLAS build in the same batch; replace `uav_barrier_all()` with resource-scoped barriers.
   - Update `DECODE`, `POSITIONS`, and `INSTANCES` HLSL constants in `rt.rs` AND mirror identically into `crates/victory-gpu/src/shader_sources.rs:1317-1420` (verify with `cargo test -p victory-gpu`).
   - Switch `LIVE` to `RwLock`, deduplicate resources before cloning, and back the live BLAS table with a 2 MiB `LiveSlab` allocated via `Host::mapped_card_buffer`.

---

### V2.2 — Intel XeSS 3.0.2 Super Resolution + XeSS Frame Generation
- **Verdict:** `NEW` | **Priority:** `P3` *(P2 if targeting non-RTX / Intel Arc GPUs)* | **Effort:** `M` | **Cache Impact:** None
- **Files Inspected:**
  - VODKA: `vodka-main/crates/larp-gpu/src/xess.rs` (686 LOC), `vodka-main/crates/larp-gpu/src/xefg.rs` (647 LOC), `vodka-main/crates/larp-gpu/src/host.rs:14745-15025`, `vodka-main/crates/larp-gpu/src/reflex.rs:154-206`
  - VIctory: `crates/victory-gpu/src/streamline.rs`, `crates/victory-gpu/src/streamline/{fsr.rs,fsr_upscale.rs,plan.rs}`

#### Code-Level Findings
- **Dynamic DLL Loading:** Both `xess.rs` and `xefg.rs` are clean pure-Rust `LoadLibraryExW` / `GetProcAddress` wrappers (zero compile-time SDK link, zero policy violations, zero cache impact). They require **three external Intel SDK DLLs** at runtime:
  - `libxess.dll` (XeSS SR 3.0.2)
  - `libxess_fg.dll` + `libxell.dll` (XeSS Frame Generation + Xe Low Latency markers)
- **Critical Correction vs CHANGELOG (RTX 4080 Super Impact):**
  - `vodka-main/crates/larp-gpu/src/xefg.rs:436-448` explicitly checks `props.max_supported_interpolations`: **Intel's `libxess_fg.dll` caps non-Intel GPUs (including NVIDIA RTX 4080 Super) to `max_supported_interpolations == 1` (2x FG only); 3x/4x FG require Intel Arc hardware.**
  - For Super Resolution on RTX 4080 Super, XeSS falls back to the DP4a kernel rather than Tensor cores (slower and lower temporal stability than Streamline DLSS 4 Transformer).
- **Pipeline Integration:**
  - `xefg.rs` creates a proxy `IDXGISwapChain4` via `xefgSwapChainD3D12InitFromSwapChainDesc`, drives `libxell.dll` (`xellSleep`, `xellAddMarkerData`), uses `UI_MODE_BACKBUFFER_HUDLESS`, and tags HUD-less color + depth + motion vectors per frame.
  - HDR10 PQ works through `xefg` because `hdr::apply_swap_chain` runs on the XeFG proxy swap chain (`vodka host.rs:15008`).
  - `vodka reflex.rs:154-206` automatically pauses NVAPI Reflex whenever XeFG is active (to avoid double sleep pacing with `libxell.dll`), overridable via `LARP_REFLEX_WITH_XEFG=1`.

#### Assessment & Recipe (If Deferred/Optional)
- On Windows 10 + RTX 4080 Super, Streamline DLSS 4 + DLSS-G 2x (plus FSR 3/4 fallback already in VIctory) completely dominates XeSS DP4a + XeFG 2x. Also note VIctory's `streamline.rs` enforces Authenticode `WinVerifyTrust` on upscaler DLLs (`streamline.rs:84-160`), which would need an explicit Intel signer/policy rule if added.
- **If ported later for vendor breadth:** Copy `xess.rs` and `xefg.rs` into `crates/victory-gpu/src/`, add `Upscaler::Xess` / `FrameGen::Xefg` branches in `streamline/plan.rs` & `host.rs` swap-chain creation, hook `xefg` HUD-less capture into `streamline.rs`'s existing HUD-less path, and gate Reflex sleep when XeFG is active.

---

### V2.3 — DLSS Ray Reconstruction
- **Verdict:** `NEW` | **Priority:** `P1` | **Effort:** `L` | **Cache Impact:** None (runtime + `shader_sources.rs`)
- **Files Inspected:**
  - VODKA: `vodka-main/crates/larp-gpu/src/rr.rs` (684 LOC), `vodka-main/crates/larp-gpu/src/rr/convert.rs` (801 LOC), `vodka-main/crates/larp-gpu/src/rr/gbuffer.rs` (325 LOC), `vodka-main/crates/larp-gpu/src/draw.rs:5845-5910`, `vodka-main/crates/larp-gpu/src/dlss.rs:1290-1525, 1770-1915`, `vodka-main/apps/larp/src/run.rs:435-445`
  - VIctory: `crates/victory-gpu/src/streamline.rs` (zero RR code currently), `crates/victory-gpu/src/streamline/abi.rs`

#### Critical Architectural Insight: Use Streamline `sl.dlss_d.dll` Instead of Raw NGX!
- VODKA invokes DLSS RR through **raw NGX** (`nvngx_dlss.dll` + `nvngx_dlssd.dll`, `NGX_FEATURE_SUPER_SAMPLING_DENOISING = 13`, `vodka dlss.rs:1318`), because VODKA decoupled DLSS SR from Streamline.
- VIctory (`crates/victory-gpu/src/streamline.rs`) uses **NVIDIA Streamline SDK 2.14.16** (`sl.interposer.dll`) with Authenticode verification. Streamline SDK 2.14.16 **natively supports DLSS Ray Reconstruction** via **`sl.dlss_d.dll`** (`kFeatureDLSS_RR = 1`) + **`nvngx_dlssd.dll`** (`sl::DLSSDOptions`, `slDLSSDSetOptions`, `slEvaluateFeature(kFeatureDLSS_RR, ...)` + resource tags `kBufferTypeAlbedo`, `kBufferTypeSpecularAlbedo`, `kBufferTypeNormals`, `kBufferTypeRoughness`, `kBufferTypeSpecularHitDistance`, `kBufferTypeBiasCurrentColorHint`).
- Therefore, VIctory can port VODKA's entire G-buffer extraction + conversion pipeline (`rr.rs`, `rr/gbuffer.rs`, `rr/convert.rs`, `draw.rs` hooks) **without building a parallel raw NGX backend!**

#### Portable Technical Components from VODKA
1. **G-Buffer Capture (`rr/gbuffer.rs`, 325 LOC):**
   - Hooks `OMSetRenderTargets` to identify the title's G-buffer pass (`pass:29/28/28/28/34/28`: `albedo` at RT0, `normals` oct24 + `gloss` at RT1, `specular F0^2` at RT2).
   - Uses a multi-size `SizeCache` so auxiliary/shadow passes don't overwrite the main render-resolution G-buffer targets.
2. **Camera Matrix & Specular Hit Distance Capture (`vodka draw.rs:5866-5881`):**
   - Captures world-to-view / projection matrices from shader hash `71883e40620a567a` (table slot 1, offset 152).
   - Captures specular hit distance texture from shader hash `63381c3250b287fa` (table slot 1, offset 56).
3. **G-Buffer Conversion & Moiré Fix (`rr/convert.rs`, 801 LOC):**
   - Pure HLSL `cs_5_1` compute pass (100% policy-compliant; zero external blobs):
     - Decodes sRGB diffuse albedo -> linear `R16G16B16A16_FLOAT`.
     - Unpacks `oct24` normals and converts `roughness = 1.0 - gloss` -> `R16G16B16A16_FLOAT` (or separate normals/roughness matching Streamline `DLSSDNormalRoughnessMode`).
     - Computes specular albedo from `F0^2` using **`EnvBRDFApprox2`** (eliminates metallic/wet-surface moiré artifacts).
     - Resamples half-res specular hit distance -> full-res `R16_FLOAT`.
     - Builds high-luma reactive mask `R8_UNORM` -> `Bias.Current.Color.Mask` (`saturate((luma - 4.0) / 12.0) * 0.85`) to prevent firefly ghosting on bright specular highlights.
   - Uses a persistent `Ring` descriptor heap (grows 6 -> 48 slots, retired via `list.hold` token tracking).
4. **VRAM-Aware SR Prewarm & Cutscene Fallback (`vodka dlss.rs:1477-1497, 1792-1860`):**
   - `LARP_DLSS_KEEP_SR` (default ON) keeps a DLSS SR context alongside RR so frames without a valid G-buffer (cutscenes, fades, menus) fall back seamlessly to DLSS SR in 0 ms without hitching.
   - `LARP_RR_PREWARM_SR` prewarms the fallback SR context when VRAM budget >= 10 GiB and >= 2 GiB free — **RTX 4080 Super (16 GiB) satisfies this automatically**, eliminating the first-cutscene synchronous stall.
5. **Title Denoisers Default-On (`vodka apps/larp/src/run.rs:435-445`):**
   - `LARP_TITLE_DENOISERS` keeps title denoisers intact by default (disabling all title denoisers caused red blotches on glass; `=0` or `=reflections` is strictly opt-in).

#### Implementation Recipe
1. Add `FEATURE_DLSS_RR = 1`, `DLSSDOptions`, `DLSSDOptimalSettings`, and G-buffer `BUFFER_TYPE_*` constants/structs to `crates/victory-gpu/src/streamline/abi.rs` (matching Streamline SDK 2.14.16 headers, with `size_of`/`offset_of` unit tests).
2. Add `sl.dlss_d.dll` (and `nvngx_dlssd.dll`) to Streamline's feature-load list when `VICTORY_DLSS_RR=1`, preserving `WinVerifyTrust` verification.
3. Port `rr/gbuffer.rs` and `rr/convert.rs` into `crates/victory-gpu/src/rr/`, mirroring `convert.rs`'s HLSL into `crates/victory-gpu/src/shader_sources.rs` for AOT compilation and tagging its scratch textures with `residency_priority::Priority::High`.
4. Hook `OMSetRenderTargets` and the two shader-hash captures (`71883e40620a567a` and `63381c3250b287fa`) in `crates/victory-gpu/src/draw.rs` behind an atomic `rr::enabled()` fast-path check (zero overhead when off).
5. In `streamline.rs`, when `VICTORY_DLSS_RR=1` and `rr::capture_frame()` succeeds, dispatch `rr::convert`, tag all G-buffer resources + `BiasCurrentColorHint`, and call `slEvaluateFeature(FEATURE_DLSS_RR)`; when G-buffer is absent (menus/cutscenes), transparently fall back to prewarmed `FEATURE_DLSS` (`VICTORY_DLSS_KEEP_SR`, `VICTORY_RR_PREWARM_SR`).

---

### V2.4 — DLSS / Streamline / DLSS-G / Reflex / MIP Bias / Series S TAAU
- **Verdict:** `COMPLEMENTARY` | **Priority:** `P0` (DLSS-G fixes) / `P1` (MIP bias, Reflex, VSync) / `P2` (UQ, snapshots, TAAU) | **Effort:** `M` *(P0 fixes: S)* | **Cache Impact:** None
- **Files Compared:**
  - VODKA: `vodka-main/crates/larp-gpu/src/{dlss.rs, dlssfg.rs, streamline.rs, reflex.rs, mip_bias.rs, host.rs:14030-14085}`, `vodka-main/apps/larp/src/hooks.rs:1700-1760, 1895-1940`
  - VIctory: `crates/victory-gpu/src/{streamline.rs, streamline/abi.rs, streamline/plan.rs, nvapi.rs, sampler.rs, host.rs:16563-16564}`, `apps/victory/src/native_1440p.rs`

#### What VIctory Already Has (Verified in Code)
- **DLSS SR `eWarnOutOfVRAM (39)` VRAM budget shedding:** `streamline.rs:500-568, 1832`, actively wired into `host.rs:16563-16564` (`framegen_reserve` + `dlss_shed_bytes` — note stale `#[allow(dead_code)]` annotations in `streamline.rs` are obsolete).
- **`Mode::Dlaa` (`"dlaa"|"native"`):** `streamline/plan.rs` already supports DLAA and defines `DLSS_ULTRA_QUALITY` in `plan::MODES` / `standard_size`.
- **Streamline 2.14.16 Authenticode (`WinVerifyTrust`):** Strong security posture (`streamline.rs:84-160`), explicit D3D12 fence-tracked `fg_snapshot`, N23 `pace_from_made` pacing, `fg_rect` black-bar subrect tagging, `gate` min-FPS gating, and FSR 3/4 upscaling & FG.

#### Actionable Gaps in VIctory vs VODKA (Prioritized)
1. **[P0 / S] Accept `eWarnOutOfVRAM (39)` in `slDLSSGSetOptions` and `slDLSSGGetState`:**
   - VODKA `streamline.rs:991, 1076-1087`: treats `code == 0 || code == 39` (`RESULT_OUT_OF_VRAM`) as success (and triggers VRAM shedding).
   - VIctory `streamline.rs:2320, 2505`: checks `code == 0` strictly! Under VRAM pressure, `slDLSSGSetOptions` / `slDLSSGGetState` return warning `39` while still populating state/enabling FG, causing VIctory to misreport failure and break DLSS-G toggling.
2. **[P0 / S] 2-Frame `dlssg_rearm()` + Focus-Regain & Stuck-at-1x Recovery:**
   - VODKA `streamline.rs:1021-1029`, `dlssfg.rs:1868-1915`: never calls `slDLSSGSetOptions` twice in the same frame; instead `dlssg_rearm()` schedules `eOff` on frame `N` and `eOn` on frame `N+1` after Alt-Tab focus regain or when `num_frames_actually_presented == 1` persists for multiple active frames ("stuck at 1x").
   - VIctory has no focus-loss rearm hook (`lifecycle.rs` `WM_ACTIVATE` does not notify `streamline`) and no stuck-1x detector.
3. **[P1 / S] Explicit `VICTORY_VSYNC` + Streamline `is_vsync_support_available` Check:**
   - VODKA `host.rs:14035-14067`, `streamline.rs:1042-1096`: reads `DLSSGState::is_vsync_support_available` before allowing `sync_interval = 1` with DLSS-G enabled (and warns/disables VSync if the driver/SL runtime reports `false`, preventing DLSS-G deadlock/stutter).
   - VIctory `streamline/abi.rs:511` **already defines** `is_vsync_support_available` in `DLSSGState` but never reads it, and has no explicit `VICTORY_VSYNC=1` control honoring it.
4. **[P1 / S] Negative Texture MIP LOD Bias (`mip_bias.rs`, 389 LOC):**
   - VODKA `mip_bias.rs` applies `LARP_MIP_BIAS`: `auto` (`log2(render_w / display_w) - 1.0`, matching NVIDIA's DLSS programming guide), `auto-soft` (`log2(render_w / display_w)`), or explicit float offset, wrapped around sampler creation with exemptions for comparison/reduction/flat-LOD (`MinLOD == MaxLOD`)/point samplers, lock-free after warmup.
   - VIctory `crates/victory-gpu/src/sampler.rs` (229 LOC) applies **zero MIP bias** when upscaling, leaving distant textures noticeably softer in DLSS Quality/Balanced/Performance.
5. **[P1 / M] Standalone Raw NVAPI Reflex (`reflex.rs`, 559 LOC) + `slReflexSleep`:**
   - VODKA `reflex.rs` calls `NvAPI_D3D_SetSleepMode`, `NvAPI_D3D_Sleep`, and `NvAPI_D3D_SetLatencyMarker` directly through `nvapi64.dll`, enabling `Off` / `On` / `Boost` low latency **even when Frame Generation is OFF**.
   - VIctory currently only initializes Streamline Reflex when `VICTORY_FRAMEGEN=1` and **never calls `slReflexSleep`**! Since VIctory **already loads `nvapi64.dll`** in `crates/victory-gpu/src/nvapi.rs` (363 LOC), adding NVAPI Reflex (or wiring `slReflexSleep` + standalone NVAPI fallback when Streamline isn't loaded) is clean and gives full Reflex Low Latency + Boost on RTX 4080 Super without requiring FG.
6. **[P2 / S] Bump `MAX_SNAPSHOTS` from `8` -> `12`:**
   - VIctory `streamline.rs:1396` uses `MAX_SNAPSHOTS = 8` vs VODKA `COPY_SLOTS = 12` (`dlssfg.rs:515+`), giving extra headroom under high-FPS / deep-queue FG bursts.
7. **[P2 / S] Expose `Mode::UltraQuality` (0.77) + 16px Scaled Alignment (`GRID = 16`):**
   - VIctory `streamline/plan.rs:403` already notes Streamline 310 SDK returns no optimal size for `DLSS_ULTRA_QUALITY` (`0xBAD00010`); VODKA handles `UltraQuality` by computing `0.77` aligned to `GRID = 16` and passing `DLSS_MAX_QUALITY` (`eMaxQuality`) to NGX/SL while feeding the `0.77` render size.
8. **[P2 / S] Series S TAAU Fallback When Upscaler Is Off (`vodka hooks.rs:1710-1729, 1906-1922`):**
   - When Series S runs with host upscaler off (or non-1080p output), forcing `frame_upscaler_pick_mode` (`0x007e_9421`) from `7` (Xbox FSR4 ACO, which hardcodes 1080p tables and divides by zero at `+0x28f03e8` at other sizes) to `6` (title TAAU) prevents crashes/stalls. VIctory's `resolution.rs` already exposes `VICTORY_UPSCALER=6` manually, but does not apply this fallback automatically on Series S.
9. **[SKIP] RTX 20/30 INT8 DLSS-G (`dlssg_sm86.dll` + `sm86_backend.dll`, `vodka streamline.rs:429-522`) & `LARP_MFG_UNLOCKER` (`vodka streamline.rs:386-427`):**
   - Unsigned 3rd-party binary hooks; unnecessary on RTX 4080 Super (native Ada SM89 optical flow + DLSS-G 2x); incompatible with VIctory's `WinVerifyTrust` policy.

#### Implementation Recipe
- **Phase A (P0, < 0.5 day):**
  1. In `crates/victory-gpu/src/streamline.rs:2320, 2505`, accept `code == 0 || code == abi::RESULT_OUT_OF_VRAM` (triggering `note_dlss_vram_warning()` on `39`).
  2. Add `REARM_STAGE: AtomicU8` (`0 = idle, 1 = send eOff this frame, 2 = send eOn next frame`) and `pub fn notify_focus_gained()` called from `victory-hle/src/modules/lifecycle.rs:548` (`WM_ACTIVATE`), plus a consecutive-1x counter in `dlssg_get_state` that triggers `dlssg_rearm()`.
  3. Bump `MAX_SNAPSHOTS` from `8` to `12` (`streamline.rs:1396`).
- **Phase B (P1, 1.5–2 days):**
  1. Port `vodka-main/crates/larp-gpu/src/mip_bias.rs` -> `crates/victory-gpu/src/mip_bias.rs` (`VICTORY_MIP_BIAS=auto|auto-soft|<float>`) and call `mip_bias::apply(&mut desc)` inside `crates/victory-gpu/src/sampler.rs` when creating anisotropic/linear non-comparison samplers.
  2. Wire `VICTORY_VSYNC=1` in `crates/victory-gpu/src/host.rs`, checking `streamline::vsync_allowed()` (which reads `DLSSGState::is_vsync_support_available`).
  3. Port `vodka-main/crates/larp-gpu/src/reflex.rs` -> `crates/victory-gpu/src/reflex.rs` extending `crates/victory-gpu/src/nvapi.rs` (`NvAPI_D3D_SetSleepMode` / `Sleep` / `SetLatencyMarker`, controlled by `VICTORY_REFLEX=off|on|boost`), deferring to Streamline Reflex + calling `slReflexSleep` when DLSS-G is active.

---

### V2.5 — HDR-Safe AMD FidelityFX RCAS / CAS Sharpening
- **Verdict:** `NEW` | **Priority:** `P1` | **Effort:** `S` | **Cache Impact:** None (runtime + `shader_sources.rs`)
- **Files Compared:**
  - VODKA: `vodka-main/crates/larp-gpu/src/sharpen.rs` (641 LOC)
  - VIctory: No equivalent for DLSS / TAAU / native (only `VICTORY_FSR_SHARPNESS` inside `crates/victory-gpu/src/streamline/fsr_upscale.rs:15`, which only runs when AMD FSR upscaling is selected).

#### Code-Level Findings
- **100% Pure Rust + Inline HLSL (`cs_5_1`, 145 lines):** Zero binary blobs, zero external DLLs, 0 encoded runs >= 64 chars (`xtask/src/policy.rs` compliant).
- **Algorithms:** Supports AMD FidelityFX **RCAS** (default — 5-tap cross with anti-ringing + optional noise/denoise attenuation) and **CAS** (optional 3x3 neighborhood contrast-adaptive sharpening), driven by `LARP_SHARPEN=0.0..=1.0` and `LARP_SHARPEN_MODE=rcas|cas`.
- **HDR-Safe Perceptual Tone-Mapping Wrapper (`SHARPEN_HDR=1`):**
  - Before computing sharpening weights, converts linear HDR taps into hue-preserving perceptual Reinhard space: `tm = sqrt(m / (1.0 + m))`, keeping chrominance ratio `c / m`.
  - After sharpening, inverts back to linear HDR and clamps to `max_linear * 1.25 + 0.25`. This prevents dark halos around bright highlights and bloom blowups on `R16G16B16A16_FLOAT` / `R11G11B10_FLOAT` pre-tonemap buffers (DLSS output is HDR linear before title tonemapping!).
- **Zero-Copy Scratch Swap:** `prepare_dlss_target` redirects DLSS output into a pooled same-format scratch UAV, then `record_from` runs the sharpening compute pass directly into the title's original output UAV (avoiding an extra copy pass).

#### Implementation Recipe
1. Port `vodka-main/crates/larp-gpu/src/sharpen.rs` -> `crates/victory-gpu/src/sharpen.rs` (`VICTORY_SHARPEN`, `VICTORY_SHARPEN_MODE`, `VICTORY_SHARPEN_DENOISE`).
2. Mirror its 145-line HLSL shader (`RCAS` + `CAS` + `SHARPEN_HDR` defines) into `crates/victory-gpu/src/shader_sources.rs::forms()` so `build.rs` AOT-compiles all 4 permutations with zero runtime `d3dcompiler` stutter.
3. Mark the pooled scratch UAV with `residency_priority::Priority::High` (note `crates/victory-gpu/src/residency_priority.rs:16, 65` already anticipates sharpening surfaces!).
4. Hook `sharpen::prepare_target()` / `sharpen::record_from()` around `slEvaluateFeature(FEATURE_DLSS)` (and `FEATURE_DLSS_RR` when ported) in `crates/victory-gpu/src/streamline.rs`.

---

### V2.6 — Frame Warp / Latewarp
- **Verdict:** `SKIP` | **Priority:** `P3` | **Effort:** `XL` | **Cache Impact:** None
- **File Inspected:** `vodka-main/crates/larp-gpu/src/framewarp.rs` (1745 LOC)

#### Why Skip (Code-Verified)
1. **Hard Dependency on Unavailable DLL (`nvngx_latewarp.dll`):** `framewarp.rs` calls NGX Feature ID 15 (`NVSDK_NGX_Feature_Latewarp`) exclusively through VODKA's raw NGX backend (`crate::dlss::ngx()`). There is **no compute-shader fallback** — without `nvngx_latewarp.dll`, the entire 1745-line module is inert.
2. **Not Practical on Windows 10 + RTX 4080 Super:** `nvngx_latewarp.dll` (NVIDIA Reflex 2 Frame Warp) is not shipped in public NVIDIA Streamline SDKs or current Windows 10 RTX 4080 Super drivers (only circulated as experimental / ReShade extractions), and cannot be verified under VIctory's Authenticode `WinVerifyTrust` policy.
3. **High Invasive Complexity for Narrow Benefit:** Requires deep coupling across raw mouse input watermarks, controller right-stick angular integration, first-person/vehicle camera hooks, and viewport projection extraction, yet is hard-capped at `1.9°` angular warp to limit disocclusion artifacts.

---

### V2.7 — HDR10 & Borderless/DPI Display Modes
- **Verdict:** `COMPLEMENTARY` | **Priority:** `P1` | **Effort:** `S–M` | **Cache Impact:** None
- **Files Compared:**
  - HDR10: `vodka-main/crates/larp-gpu/src/hdr.rs` (290 LOC) vs `crates/victory-gpu/src/hdr.rs` (241 LOC); `vodka-main/crates/larp-hle/src/modules/display.rs` vs `crates/victory-hle/src/modules/display.rs`; `vodka-main/crates/larp-gpu/src/fsrfg.rs:160-359` vs `crates/victory-gpu/src/streamline/fsr.rs:501-1089`
  - Display / Window / DPI: `vodka-main/crates/larp-gpu/src/host.rs:15895-16395`, `vodka-main/crates/larp-gpu/src/dxgi.rs` vs `crates/victory-gpu/src/host.rs:16150-16425`, `crates/victory-gpu/src/dxgi.rs`, `crates/victory-hle/src/modules/lifecycle.rs:356-427, 548-560, 715-747`, `apps/victory/src/run/display.rs`
  - *(Verified `larp-loader/src/windows.rs` and `victory-loader/src/windows.rs` are both PE image loaders only — zero windowing/DPI code.)*

#### Side-by-Side Diff
| Sub-feature | VIctory (`windows10`) | VODKA (`vodka-main`) | Winner / Action |
|---|---|---|---|
| **Multi-monitor HDR detection** | Checks **adapter 0, output 0 only** (`hdr.rs`) — breaks if HDR monitor is secondary! | Iterates **all adapters & all outputs** (`output_desc` + `pick_output`, `hdr.rs:111-130`), preferring the first HDR-enabled output. | **VODKA-BETTER — Port** |
| **HDR10 Static Metadata (`SetHDRMetaData`)** | Calls `SetColorSpace1` only; never sends mastering/MaxCLL/MaxFALL metadata. | Calls `IDXGISwapChain4::SetHDRMetaData(DXGI_HDR_METADATA_TYPE_HDR10, ...)` with BT.2020 primaries & display luminance (`hdr.rs:133-145, 223`). | **VODKA-BETTER — Port** |
| **SDR swap-chain safety & `reset_active()`** | Skips `SetColorSpace1` on SDR swap chains; exposes `reset_active()`. | Calls `SetColorSpace1(SRGB)` even on SDR. | **OURS-BETTER — Keep** |
| **HDR10 Paper White UI compositing** | Full PQ UI compositing with `paper_white_nits` in `compose.rs` / `shader_sources.rs:14-78`. | Same + `pq_word()` helper for CPU-drawn overlays (`hdr.rs:100`) & `"1"|"on"|"true"|"yes"` parsing. | **COMPLEMENTARY — Port `pq_word` + bool parser** |
| **FSR FG HDR10 (`R10G10B10A2_UNORM` PQ)** | `streamline/fsr.rs:941-943` ONLY sets `FG_HIGH_DYNAMIC_RANGE` for `DXGI_FORMAT_R16G16B16A16_FLOAT`; **misses HDR10 PQ** (`R10G10B10A2_UNORM` + `hdr_active()`)! | `fsrfg.rs:175-188, 339-348` sets `HIGH_DYNAMIC_RANGE` for `R10G10B10A2_UNORM && hdr_active()` AND passes `(TRANSFER_PQ, [0.0, 10000.0])`. | **VODKA-BETTER — Port** *(note: VIctory uses FidelityFX's swap-chain FG callback rather than `DISPATCH_FRAMEGENERATION`, so set `FG_HIGH_DYNAMIC_RANGE` in `create_flags` when `format == R10G10B10A2_UNORM && crate::hdr::hdr_active()` and verify PQ swap-chain transfer with `ffx_framegeneration`)* |
| **DXGI mode/refresh & HLE display** | `dxgi.rs` (`VICTORY_DISPLAY_MODE`, `VICTORY_DISPLAY_REFRESH`, `enumeration_not_found`); `display.rs` uses `write_unaligned` + unit tests. | Equivalent HLE display; simpler `dxgi.rs`. | **OURS-BETTER — Keep** |
| **Per-Monitor DPI v2 Borderless Placement** | `lifecycle.rs:356-427` uses a 3s + 7s timer (`display_later`), `VICTORY_DPI_AWARE=1` is **off by default** (`lifecycle.rs:716`), `host.rs:16377` relies on non-DPI-aware logical sizes -> blurry/misplaced borderless on 125%/150%/200% Windows scaling! | `vodka host.rs:15895-16395` wraps placement & tearing geometry in `PerMonitorDpiAwareness` RAII (`SetThreadDpiAwarenessContext(-4)`), preserving physical-pixel accuracy even when process-wide DPI awareness is off. | **VODKA-BETTER — Port** |
| **`WM_ACTIVATE` Z-order + Backdrop + Refit** | `lifecycle.rs:548-560` does NOT toggle `HWND_TOPMOST`/`HWND_NOTOPMOST` on `WM_ACTIVATE`, has NO black letterbox backdrop window, and does NOT refit on `WM_DISPLAYCHANGE`/`WM_DPICHANGED`/`WM_WINDOWPOSCHANGED`. | Toggles topmost/notopmost cleanly on `WM_ACTIVATE` for seamless Alt-Tab, spawns `larp-backdrop` black window behind letterboxed borderless windows, refits on `WM_DISPLAYCHANGE`/`WM_DPICHANGED`/`WM_WINDOWPOSCHANGED`, supports `EXACT`/`STRETCH`/fit modes. | **VODKA-BETTER — Port** |

#### Implementation Recipe
1. **HDR10 (`crates/victory-gpu/src/hdr.rs`):** Replace single-output `EnumAdapters1(0)` / `EnumOutputs(0)` with VODKA's multi-adapter/multi-output `pick_output` scan; add `SetHDRMetaData(DXGI_HDR_METADATA_TYPE_HDR10, ...)` after `SetColorSpace1(G2084_P2020)` succeeds; accept `"1"|"on"|"true"|"yes"`; add `pq_word()`. Retain VIctory's `reset_active()` and SDR no-op behavior.
2. **FSR FG HDR10 (`crates/victory-gpu/src/streamline/fsr.rs:941`):** Update `create_flags()` to set `FG_HIGH_DYNAMIC_RANGE` when `format == DXGI_FORMAT_R16G16B16A16_FLOAT || (format == DXGI_FORMAT_R10G10B10A2_UNORM && crate::hdr::hdr_active())`, and ensure `stale` check (`fsr.rs:727`) includes `hdr_active()` so HDR toggles recreate the FG context cleanly.
3. **DPI-Aware Borderless & Z-Order (`crates/victory-hle/src/modules/lifecycle.rs` + `crates/victory-gpu/src/host.rs`):** Add VODKA's `PerMonitorDpiAwareness` RAII helper (`SetThreadDpiAwarenessContext(-4)` via `GetProcAddress` for Win10 >= 1703 compatibility), use it inside `apply_display()` and `monitor_sizes()`, add `WM_ACTIVATE` topmost/notopmost toggling + `WM_DISPLAYCHANGE`/`WM_DPICHANGED` refit, and optionally spawn a `WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE` black backdrop window when borderless letterboxing has bars.

---

### V2.8 — Built-in Ultrawide (`crates/larp-ultrawide/` — VI-Ultrawide v0.1.9)
- **Verdict:** `VODKA-BETTER` | **Priority:** `P1` | **Effort:** `M` | **Cache Impact:** None *(except >4096px `tiles.rs` rewrites compute shader blobs, which naturally hash cleanly in B1)*
- **Files Inspected:**
  - VODKA: all 6 files in `vodka-main/crates/larp-ultrawide/src/` (`lib.rs` 106 LOC, `options.rs` 358 LOC, `patches.rs` 1395 LOC, `sys.rs` 55 LOC, `tiles.rs` 436 LOC, `window.rs` 77 LOC) + `vodka-main/apps/larp/src/mods.rs:137-185`
  - VIctory: `crates/victory-gpu/src/hud_layout.rs` (381 LOC), `apps/victory/src/native_1440p.rs` (222 LOC), `apps/victory/src/run/display.rs` (140 LOC), `crates/victory-loader/src/resolution.rs` (430 LOC), `apps/victory/src/run.rs:202-320`, `crates/victory-hle/src/mapmouse.rs`

#### Code-Level Findings
1. **Exact Binary Match:** `larp-ultrawide/src/patches.rs:889` targets `BUILDS = [(0x6AF783D4, 0xB06D000, "1.0.2.1")]` — the **exact retail build 1.0.2.1** (`RETAIL_BUILD = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93"`) used throughout VIctory! Every single patch is hardcoded-RVA + **strict byte-for-byte pre-verification** (`differing()`) so mismatched builds refuse cleanly without partial writes.
2. **Far Superior Coverage vs VIctory's Current Native Ultrawide:**
   - VIctory's `native_1440p.rs` + `run/display.rs` only supports a small hardcoded list (`2560x1440`, `3440x1440`, `1920x1200`), requires `Console::SeriesX`, and `hud_layout.rs` only shifts/scales the minimap viewport (leaving Scaleform pause menus, stretched confirmation dialogs, loading screen artwork cropping, and pause-map cursor alignment unaddressed).
   - `larp-ultrawide` supports **any resolution `640x360`..`7680x4320`** (21:9, 32:9, 16:10, 4:3, 5K/8K, or DPI-aware `auto_res = true` via `SetThreadDpiAwarenessContext(-4)`), plus:
     - Full Scaleform HUD & pause-submenu proportional 4K scaling (`HUD_SITES` 66 sites + `SETVP` `menu_cave` + `ui_cave`, configurable `hud_scale = 0.8..2.0`).
     - Full pause-map 3D camera / overlay / cursor-ring coordinate alignment (`pause_map`, `patches.rs:622-752`).
     - Unstretched full-screen prompt canvases (`fit_cave`, `patches.rs:343-361`) and uncropped 16:9 loading-screen artwork (`showall_cave`, `loading_art = fit|fill`, `patches.rs:371-402`).
     - Dynamic render-target heap (`0x6186250`), back-buffer pool (`0x247ad45`), and 64 KB page pool (`0x1d488ac` + relocated `PAGES_MEM` array) scaling for >4K / native-scale renders.
     - FOV multiplier (`fov_scale = 0.5..2.0`) and `disable_upscaling = off|game|full`.
     - **Lighting past 4096 render px (`tiles.rs`, 436 LOC):** Hooks `D3D12XboxCreateDevice` IAT (`0x6793C18`) when render width > 4096 px and rewrites GFX10 compute shaders (`DXBC -> DXIL -> XDAT -> XBCH` zlib) to move lighting-tile `x` bit 8 into unused `flags` bit 30, fixing the hard unlit black strip right of 4096 px on 5K/8K/32:9 native renders!
3. **RVA Interaction Audit with VIctory (Crucial Details!):**
   - `native_1440p.rs` overlaps `PRESET_TABLE[4]` (`0x615c100`), `SCANOUT_RESERVATION` (`0x247ad4a`), `UI_VIEWPORT_LOAD` (`0x58048d8`), and `RENDERER_SELECTION` (`0x007e_9421`) / `UPSCALER_SIZING` (`0x028e_f69a`). Notably, `patches.rs` **already contains explicit compatibility recognition** for VIctory's `native_1440p` / `resolution.rs` bytes (`resolve_output` at line 181, `cur_pool` at line 284, `SCREEN_RECT` at line 307, and skipping `0x007e_9426` when already `909090` at line 268).
   - **However**, running `native_1440p::prepare_output` + `hud_layout.rs` simultaneously with `larp-ultrawide` would fight over viewport scaling (`hud_layout.rs` assumes a 3840x2160 HUD on 3440x1440 whereas `larp-ultrawide` lays out the entire UI at `5160x2160`). Therefore, `VICTORY_ULTRAWIDE=1` must **bypass `native_1440p::prepare_output` and disable `hud_layout`**, while still cleanly composing with **`native_1440p::prepare_upscaler`** (DLSS/FSR)!
   - **`crates/victory-hle/src/mapmouse.rs`:** Zero instruction-byte overlap! `mapmouse.rs` hooks function entry prologues (`0x0232_2ea0`, `0x0232_46d0`, etc.), while `patches.rs::pause_map` hooks interior sites (`0x2322FEC`, `0x2324701`, `0x2324714`, `0x232474A`, etc.). Still test mouse-on-map hover/click with `hud_scale` active.
4. **Policy & Hygiene Notes:**
   - Passes `xtask/src/policy.rs` cleanly (`patches.rs` max alphanumeric run = 122 chars, well under 512; total crate ~129 KB across 6 `.rs` files).
   - **Fix needed during port:** `patches.rs:1337` unit test writes to hardcoded Unix path `"/tmp/out_patch.bin"` (fails on Windows `cargo test`) -> change to `std::env::temp_dir().join("out_patch.bin")` or remove temp-file dumps from tests.
   - **Synchronous Improvement over VODKA:** Instead of spawning `ultrawide-patcher` to poll `VirtualQuery` every 1 ms with `Gate::settle()`, VIctory owns the exact post-load pre-execution window in `apps/victory/src/run.rs:322-491`. Expose a synchronous `victory_ultrawide::apply_in_memory(image.base(), &opts)` called deterministically right after `victory_loader::load()` and before `spawn_main()`!

#### Implementation Recipe
1. Create workspace crate `crates/victory-ultrawide/` ported from `vodka-main/crates/larp-ultrawide/` (depends on `miniz_oxide` for `tiles.rs`, matching workspace). Fix `/tmp/out_patch.bin` in tests and add synchronous `apply_in_memory(base: usize, opts: &Options)` alongside `uw-options.ini` loading (`ultrawide/uw-options.ini` beside `victory.exe`).
2. Wire `VICTORY_ULTRAWIDE=1` in `apps/victory/src/run.rs`:
   - Before `native_1440p::prepare_output`: if `VICTORY_ULTRAWIDE=1`, read `uw-options.ini`, skip `native_1440p::prepare_output` (so it doesn't fight `patches.rs`), still allow `native_1440p::prepare_upscaler` when DLSS/FSR is requested (unless `disable_upscaling = full`), and do not activate `hud_layout.rs` viewport shifting.
   - Right after `victory_loader::load(&prepared, &images)?` (line 322) and before `spawn_main()` (line 527): invoke `victory_ultrawide::apply_in_memory(image.base(), &opts)` synchronously, and start `window::borderless_watcher` only if `opts.borderless != Off` and `VICTORY_DISPLAY` is unset.

---

### V2.9 — Dynamic Weather Fix (`apps/larp/src/weather.rs`)
- **Verdict:** `NEW` | **Priority:** `P1` | **Effort:** `S` | **Cache Impact:** None
- **Files Inspected:**
  - VODKA: `vodka-main/apps/larp/src/weather.rs` (1359 LOC, 54 KB), `vodka-main/crates/larp-game/src/hooks.rs:1968-2094, 2158-2210`, `vodka-main/apps/larp/src/run.rs:286`
  - VIctory: `crates/victory-loader/src/detour.rs:216-250, 479`, `crates/victory-game/src/`, `apps/victory/src/run.rs:455-534`

#### What Game Bugs It Fixes (7 Root-Cause Fixes in Retail Build `1.0.2.1`)
1. **Fix 1 — `SET_WEATHER_TYPE` overtime persist bug (3-byte patch at `+0x3E9_5141`):** `mov r8b, 1` (`41 B0 01`) -> `mov r8b, bl` (`41 88 D8`) so `bPersist = 0` is actually honored on overtime weather transitions instead of permanently locking weather.
2. **Fix 2a/2b/2c — Season lookup, unmapped handoff & mid-overtime persist clear (`find_weather_in_season`, `handoff_to_dynamic`, `clear_weather_persist`):** Builds a runtime generic <-> seasonal equivalence graph directly from the title's own in-memory `SetEntry` / `CycleEntry` / `DayPattern` tables (zero embedded game data tables or strings!), clamps `*out_day_off >= 0` so 1970-01-XX never underflows into 1969, falls back cleanly when `allow_fallback == 0` fails lookup, and clears `persist_after_over` during mid-overtime clear.
3. **Fix 3a/3b/3c — Shifted clock-domain alignment (`update_overtime`, `update_dynamic`, `eval_offset_hours`):** Aligns Stage-2 overtime release probes, `hold_until_epoch_sec` expiry checks, and forecast offset queries to the shifted `(clock + day_offset + time_offset)` domain, clearing stale/mismatched hold timers and guarding `over_dur_ms <= 0` against `0/0` NaN.
4. **Fix 4 — Day-0 unsigned wraparound (`get_prev_day_pattern`):** Replaces buggy unsigned `(day_idx - 1) % num_days` with `(day_idx + num_days - 1) % num_days`.
5. **Fix 5 — Missing `_RESET_WEATHER_OVERRIDES` body (`reset_weather_overrides`):** Implements clearing residual lock/freeze/persist flags inside the title's empty lock/unlock stub (skipping native-ID discovery queries where `arg_count < 0`).
6. **Fix 6 — Monotonic seasonal schedule sync (`update_dynamic` + `weather_clock_load`):** Reconciles `(active_cycle_idx, active_season_idx)` monotonically forward when story progression condition hashes advance (never demoting subseasons, only while in freeroam with no active mission/lock/transition).
7. **Fix 7 — Free-roam orphaned-lock watchdog (`update_dynamic`, `weather_clock_save`, `weather_clock_load`):** Releases permanently orphaned weather locks/freezes after `15s` post-mission, `30s` post-save, or `120s` freeroam while the in-game clock is running.

#### Architecture, Compatibility & Conflict Audit
- **Hook Mechanism:** Uses hardcoded RVAs keyed strictly to exact BLAKE3 image hash `b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93` (retail build 1.0.2.1), with **full pre-verification of all 11 sites** before touching memory (`weather.rs:1172-1196`) and **`install_all_atomic()`** (`weather.rs:1106-1139`) which rolls back every previously placed patch/detour in reverse order and zeroes all trampoline pointers if ANY site fails, only publishing `AT` after all 11/11 succeed.
- **Exact Drop-In Match with VIctory's `victory-loader::detour`:**
  - `crates/victory-loader/src/detour.rs:216` already provides `pub unsafe fn detour(target: usize, displaced: &[u8], rip_relative: &[usize], hook: usize, original: &AtomicUsize) -> Result<(), DetourError>` and `detour.rs:479` provides `pub unsafe fn patch(target: usize, old: &[u8], new: &[u8]) -> Result<(), DetourError>` — **identical signatures** to `larp_loader::detour` / `larp_loader::patch`!
- **Zero RVA Conflicts in VIctory:** Searched the entire VIctory codebase (`crates/**`, `apps/**`) for all 11 weather RVAs (`0x3E9_5141`, `0x3EB_8510`, `0x3E8_FC40`, `0x237_0A60`, `0x237_0C10`, `0x237_0E40`, `0x237_0F00`, `0x237_0F50`, `0x237_1B40`, `0x288_0CB0`, `0x288_0D50`) — **0 matches / 0 conflicts**.
- **Opt-In & Policy Safety:** Strictly opt-in (`VICTORY_WEATHER_FIX=1`, off by default), zero external DLLs, zero embedded game strings/tables, max alphanumeric run = 64 chars (the BLAKE3 hash in the unit test) -> 100% `xtask/src/policy.rs` compliant.

#### Implementation Recipe
1. Add `crates/victory-game/src/hooks.rs` (exported from `crates/victory-game/src/lib.rs`) containing `Function`, `Load`, `Weather`, `WeatherCalls`, `WeatherGlobals`, and the `b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93` table from `vodka-main/crates/larp-game/src/hooks.rs:1968-2094, 2158-2210`, plus its integrity unit test (`hooks.rs:2295-2333`).
2. Copy `vodka-main/apps/larp/src/weather.rs` -> `apps/victory/src/weather.rs`, renaming `larp_game` -> `victory_game`, `larp_loader` -> `victory_loader`, and `LARP_WEATHER_FIX` -> `VICTORY_WEATHER_FIX` (keeping its 2 unit tests including atomic rollback verification).
3. In `apps/victory/src/run.rs` (inside the `#[cfg(windows)] if execute` pre-launch hook block around line 491, right before `spawn_main`), call `weather::install(&hash, image.base());`.

---

## Recommended Porting Sequence for VIctory (`windows10`)

1. **Wave 1 — P0 Stability & Correctness (Quick Wins, ~1–2 days):**
   - **V2.4 P0:** Accept `eWarnOutOfVRAM (39)` in `slDLSSGSetOptions`/`slDLSSGGetState`, add 2-frame `dlssg_rearm()` on `WM_ACTIVATE` / stuck-1x, bump `MAX_SNAPSHOTS` 8->12.
   - **V2.1 P0:** Strip `ALLOW_COMPACTION` on `PERFORM_UPDATE`, preserve `Structure::compactable`, add `PERFORM_UPDATE` geometry/flag validation, `PREFER_FAST_TRACE` TLAS-only, `BuildBatch` BLAS->TLAS scoped UAV barrier, and `DECODE`/`POSITIONS` sanitization (+ `shader_sources.rs` mirror).
2. **Wave 2 — P1 High-Value Graphics, Display & Gameplay (3–5 days):**
   - **V2.5:** HDR-safe AMD RCAS/CAS sharpening (`sharpen.rs` + `shader_sources.rs`).
   - **V2.4 P1:** `mip_bias.rs` (`VICTORY_MIP_BIAS`), `VICTORY_VSYNC` + `is_vsync_support_available`, standalone NVAPI `reflex.rs` + `slReflexSleep`.
   - **V2.7:** Multi-monitor HDR `pick_output` + `SetHDRMetaData(HDR10)` + FSR FG HDR10 flag + Per-Monitor DPI v2 RAII borderless placement & `WM_ACTIVATE` Z-order/backdrop.
   - **V2.9:** Opt-in `VICTORY_WEATHER_FIX=1` (`apps/victory/src/weather.rs` + `victory-game/src/hooks.rs`).
   - **V2.1 P1:** `LiveSlab` (2 MiB VRAM bump slab via existing Win10 CVV `mapped_card_buffer`) + `LIVE` `RwLock` + `INSTANCES` `Load4`.
3. **Wave 3 — P1/P2 Major Feature Additions (5–7 days):**
   - **V2.8:** `crates/victory-ultrawide` (synchronous in-memory integration, mutually exclusive with `native_1440p::prepare_output`/`hud_layout`).
   - **V2.3:** DLSS Ray Reconstruction via Streamline `sl.dlss_d.dll` (`FEATURE_DLSS_RR = 1`) + `rr/{gbuffer.rs, convert.rs}` + `RR_PREWARM_SR`.
   - **V2.4 P2:** `Mode::UltraQuality` (0.77) + 16px alignment + automatic Series S TAAU fallback.
4. **Deferred / Skipped:**
   - **V2.2 (XeSS 3.0.2 SR + XeFG):** Defer (`P3` on RTX 4080S; only worth porting if expanding non-RTX/Arc support).
   - **V2.6 (Frame Warp / Latewarp):** **Skip** (`nvngx_latewarp.dll` unavailable on public Win10 RTX 4080S drivers).

