# Domain V3 Audit: Shader Compiler (`victory-shader` vs `vodka-main/larp-shader`), Post-Processing & `shader_replace` Policy

> All findings are verified directly from Rust source in `crates/victory-shader/`, `crates/victory-gpu/`, `vodka-main/crates/larp-shader/`, `vodka-main/crates/larp-gpu/`, `docs/asset-policy.md`, `xtask/src/policy.rs`, `crates/victory-shader/tests/sources.rs` (B1), and `crates/victory-shader/tests/slots.rs` (C1).

---

## Executive Summary

| Item ID | Feature | Verdict | Priority | Effort | Cache Impact | Target Files in VIctory |
|---|---|---|---|---|---|---|
| **V3.1a** | `USER_ZERO` dynamic cbuffer row fix (`#2811` black/flashing textures on NVIDIA 20–50) | `NEW` | **P0** | S | FULL (NVIDIA graphics stages; add `host_nvidia()` to `host_settings()`) — **C1 collision warning: MUST use `0x110`, NOT `0x10a`!** | `crates/victory-shader/src/emit/{shader.rs, lower.rs, mod.rs}`, `crates/victory-shader/tests/slots.rs`, `crates/victory-gpu/src/draw.rs` |
| **V3.1b** | `CB_SHADER_MASK` compact PS color export routing (`#3260` mirror makeup / dense EXPs) | `NEW` | **P1** | S | FULL (touches core `native.rs` + `lower.rs`) | `crates/victory-shader/src/{native.rs, io.rs, emit/lower.rs}` |
| **V3.1c** | `BOUNDED_SCALAR_READS` (`#3259`/`#3261`) | `OURS-BETTER` (`SKIP`) | — | — | None | N/A — VIctory uses bounded per-view `raw_twin` (`RAW_VIEWS`), never unbounded `BYTES_IN_HEAP` |
| **V3.1d** | `bitcode/opt.rs` missing perf passes (`INT_RANGE`, `IDIOMS`/`retype_float_joins`, `DOM_LOADS`, `coalesce_raw_loads` + `narrow_raw_loads` `#142`, `hoist_heap_handles`, `simplify_select_trees`, `fold_simple_diamonds`, `fold_uniform_wave_reads`, `heap_index_kinds` `#1723`, O(N) `simplify_cfg` `#3758`, `InstSet` CSE + `Writer::with_capacity`) | `COMPLEMENTARY` | **P1** | L | FULL (core `bitcode/opt.rs` + `bitcode.rs`; batch all core compiler edits into ONE cache epoch!) | `crates/victory-shader/src/emit/{bitcode.rs, bitcode/opt.rs}` |
| **V3.1e** | `narrow_guarded_selects` red-smoke fix (`#222`) | `OURS-BETTER` | P3 | S | None (add regression test only) | `crates/victory-shader/src/emit/bitcode/opt.rs` (unit test) |
| **V3.1f** | `bitcode.rs:872`→`1181` `"use of a void value"` panic hardening | `COMPLEMENTARY` | **P0** | S | FULL (bundled in same `opt.rs`/`bitcode.rs` batch) | `crates/victory-shader/src/emit/{bitcode.rs, bitcode/opt.rs}` |
| **V3.1g** | `bitcode/pairs.rs` 2-lanes-per-thread Wave64→Wave32 rewrite (LDS-free CS without barriers/meetings) | `COMPLEMENTARY` | **P2** | L | **SCOPED** (`SCOPED_LANE_PAIRS` gated on `wave64_cs && host32 && lds == 0`) | `crates/victory-shader/src/emit/{bitcode/pairs.rs, shader.rs, lower.rs, mod.rs, by_hash.rs}`, `tests/sources.rs` |
| **V3.2a** | `#3251` `rcp_quantized` / `rcp_rounded` (4×4 water/glass SSR squares on NVIDIA) | `NEW` | **P0** | S | FULL (bundled in core `lower.rs` batch) | `crates/victory-shader/src/emit/lower.rs` |
| **V3.2b** | `fract() < 1.0` clamp (`Lower::fract` with `OGE(r, 1.0)` → `0x3f7f_ffff`) | `NEW` | **P1** | S | FULL (bundled in core `lower.rs` batch) | `crates/victory-shader/src/emit/lower.rs` |
| **V3.2c** | Water foam `v_mul_legacy_f32` (`0*Inf/NaN→0`) + `strict_fp_insts` backward cone | `OURS-BETTER` | P3 | M | None (required ONLY if selective `fast_fp` / `contract_non_strict_fmad` is later ported) | `crates/victory-shader/src/emit/{bitcode.rs, bitcode/opt.rs, lower.rs}` |
| **V3.2d** | `#3531` `idle_lds_reads` (`CS_CullWaterPatchesUsingCalmingInfo`) | `OURS-BETTER` | — | — | None | N/A — VIctory clamps ALL LDS accesses generally (`lds_bounds()`, `lower.rs:6606`) |
| **V3.2e** | Unfused `v_mad`/`v_mac` (skin/clothing Z-fighting) | `EQUIVALENT` | — | — | None | Already unfused in `crates/victory-shader/src/emit/lower.rs:10189-10206` |
| **V3.2f** | `RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES` (`0x200`) in `rayquery.rs` | `EQUIVALENT` | — | — | None | Already present at all 3 sites in `crates/victory-shader/src/emit/rayquery.rs:44,142,248,617` |
| **V3.2g** | `SHIFT_STRUCTURE` (`shows_structure`) | `SKIP` | — | — | None | Only used by decompiled `shaders/replace/trace_shadow_rays.hlsli`; VIctory C2 HWRT uses `SLOT_RTAS` (`t245..=t248`) |
| **V3.2h** | `by_hash/*` comparison (VODKA 15 modules vs VIctory 7 modules) | `OURS-BETTER` | — | — | None | VIctory generalized 7 of VODKA's hash tables; VODKA's `by_hash/code.rs` violates Rule #1! |
| **V3.3a** | GIMZZY `meshexact.rs` + `meshcounts.rs` (`exact setMeshOutputCounts`) | `NEW` | **P1** | M | **SCOPED** (`SCOPED_MESHEXACT` + `SCOPED_MESHCOUNTS`, gated on `HwStage::Ms` — **0% invalidation** on VS/PS/CS!) | `crates/victory-shader/src/emit/{meshexact.rs, meshcounts.rs, lower.rs, mod.rs, by_hash.rs}`, `lib.rs`, `tests/sources.rs` |
| **V3.3b** | GIMZZY `interphigh.rs` (`v_interp_p2_f16` `op_sel[3]`/clamp/omod) | `OURS-BETTER` | — | — | None | Already unconditionally live in `crates/victory-shader/src/emit/lower.rs:12548-12564` (originally `VIctory e29391f`) |
| **V3.3c** | GIMZZY `LARP_MESH_EDGE_FLAGS` (`0x1FF` corner index mask) | `OURS-BETTER` | — | — | None | Already unconditionally `0x1FF` in `crates/victory-shader/src/emit/lower.rs:14746` |
| **V3.3d** | GIMZZY `f16native.rs` (`f16_short` 19–24 ops vs 43-op emulation) | `OURS-BETTER` (`SKIP`) | — | — | None | VIctory defaults to 1-op `legacyF32ToF16` (`lower.rs:4461`), 7-op `f16_toward_zero`, 24-op `f16_nearest` via `SCOPED_ROUND16` |
| **V3.4** | Post-Processing Toggles (`emit/postfx.rs`: DoF, Vignette, Dark Edges, Heat Haze + `aim_vignette` exe patch) | `NEW` | **P2** | M | **0% invalidation when all 5 ON (default)**; per-program (`postfx_key`) when toggled OFF; `SCOPED_POSTFX` keeps edits scoped! | `crates/victory-shader/src/emit/{postfx.rs, mod.rs, by_hash.rs}`, `crates/victory-gpu/src/shader_cache.rs`, `apps/victory/src/run.rs` (for `aim_vignette`), `apps/victory-launcher` |
| **V3.5a** | `shaders/replace/` (~111 HLSL + `.views` + `.interface`, 184 files / 43.00 MiB) | **`SKIP` (POLICY VIOLATION)** | — | — | None | **FORBIDDEN** by `docs/asset-policy.md` Rule #1 + `xtask/src/policy.rs` (12 files > 1 MiB, 69 disallowed extensions) |
| **V3.5b** | `shader_replace.rs` runtime `.dxil` override loader | `SKIP` | — | — | None | Incompatible with VIctory C1 slots & `raw_twin` ABI; 20 retired replacements broke NVIDIA; B12 shadow policy & C2 HWRT already cover its real goals |

> **Key Strategic Finding:** Batch all **core** compiler fixes (`USER_ZERO`, `CB_SHADER_MASK`, `rcp_quantized`/`rcp_rounded`, `fract() < 1.0`, `opt.rs` passes, `bitcode.rs` void-value hardening) into **one single coordinated PR/release** so users pay **only one** shader cache rebuild instead of 5 separate full invalidations! Put `meshexact`/`meshcounts`, `postfx`, and optional `pairs.rs` into **B1 `scoped_sources()`** so future tuning of those subsystems invalidates 0% of unrelated shaders.

---

## V3.1 — DXIL Optimizer (`bitcode/opt.rs`, `bitcode/pairs.rs`) & Critical Fixes

### 1. Architecture & Pass-by-Pass Comparison (`opt.rs`: VODKA 540 KB / 13,198 lines vs VIctory 369 KB / 8,452 lines)

**Where VIctory is AHEAD of VODKA (`OURS-BETTER`):**
1. **Alias-aware `LOADS` + Thread-Private Store-to-Load Forwarding + Overwritten DSE** (`crates/victory-shader/src/emit/bitcode/opt.rs:1556-1708, 2000-2436`): VIctory tracks `PtrRoot`, `PtrPath`, and `escaped_globals` (distinguishing `space 0` thread-private, `space 3` shared LDS, constant tables, and DXIL resource memory), forwarding local stores to loads and eliminating overwritten dead stores within a block. VODKA has NO pointer alias analysis or local DSE.
2. **Read-After-Read `BARRIERS` Coalescing** (`crates/victory-shader/src/emit/bitcode/opt.rs:310-366, 2264-2365`): VIctory's `BarrierTracker` (`RarState::AfterAnchor` / `AfterMid`) eliminates redundant barriers between consecutive non-escaping LDS read phases as well as adjacent barriers. VODKA only has adjacent `dedup_barriers` (`opt.rs:781`).
3. **Full Natural-Loop `LICM` with Lazy Preheader Splitting** (`crates/victory-shader/src/emit/bitcode/opt.rs:2500-2787`): VIctory splits conditional entry edges (`split_preheader`) lazily, guards `WriteKind::All` (`dx.op.discard`) for wave uniformity, and validates `is_in_bounds_const_global_ptr`. VODKA's `hoist_loop_invariant` (`opt.rs:6011`) skips every loop without an existing unconditional preheader.
4. **Full Conjunction/Negation Guarded-Demand Lattice (`simplify_guarded_uses`)** (`crates/victory-shader/src/emit/bitcode/opt.rs:2799-3386`): Starts strictly from live roots (`has_effect` / `CondBr`), propagates `Demand::UnderTrue(Conj)` (up to 8 conjuncts, across `Op::Phi` and `i1` `Bin::And`) and `Demand::UnderFalse(u32)`, and skips `Demand::Unused` instructions (`opt.rs:3262`). This cleanly subsumes BOTH VODKA's `narrow_guarded_selects` (`opt.rs:6114`) AND `remove_guarded_selects` (`opt.rs:870`) while being **structurally immune to the `#222` red-smoke bug** (see below).
5. **RDNA4 `getDimensions` Block-Split Preservation in `simplify_cfg`** (`crates/victory-shader/src/emit/bitcode/opt.rs:3522-3533`): Preserves the block split after `dx.op.getDimensions` (`descriptor_data.rs`) so `amdxc64.dll` does not crash. VODKA's `simplify_cfg` lacks this guard.

**Where VODKA has Genuine Passes & Bugfixes VIctory Lacks:**

| Pass / Fix in VODKA (`vodka-main/.../opt.rs` & `lower.rs`) | Exact Location | Status in VIctory | Verdict & Notes |
|---|---|---|---|
| **`narrow_guarded_selects` red-smoke fix (`#222`)** | `opt.rs:6114-6251`, test `:11530-11581` | **Immune** via `simplify_guarded_uses` (`opt.rs:2799-3386`) | `OURS-BETTER`. VODKA's bug was mutating a shared operand (`uses[v]==1`) from a now-dead inner `select`. VIctory seeds demand ONLY from live side-effect roots and skips `Demand::Unused` (`opt.rs:3262`). Port the regression test (`11530-11581`) to `victory-shader` to lock in immunity. |
| **4-lane Raw SRV Load Coalescing (`coalesce_raw_loads` + `coalesce_raw_reads`)** | `opt.rs:4011-4208` (`LOADS`), `:5250-5579` (`WIDE`) | **Missing** (VIctory's `WIDE=64` only widens multi-dword console loads in `lower.rs` and is OFF by default) | `VODKA-BETTER` (P1). Merges separate consecutive scalar `dx.op.rawBufferLoad.{i32,f32}` calls (up to 4 dwords, mask `1/3/7 → 15`) with matching base/terms in the same block & memory region. Cuts L1/TEX load issue count significantly on NVIDIA. |
| **`narrow_raw_loads` (RTX 50 white-cutscene fix `#142`)** | `opt.rs:5889-5947`, test `:13115` | **Missing** (needed if raw-load widening is ported or for wide console loads with dead trailing lanes) | `COMPLEMENTARY` (P1). Trims **trailing** unused lanes (`mask` `15→7/3/1`) while **NEVER shifting the base offset forward** for unused leading lanes (shifting `LuminanceMinMaxDownsampleInitCS` `5e436c09d90ed218` from `+64` mask 7 to `+72` mask 1 miscompiled on RTX 50 driver `610.x`, causing 21:9 cutscene auto-exposure runaway to white). |
| **`INT_RANGE` (`unsigned_max`, `add_cannot_wrap`, `low_bits_zero`, `simplify_integer`)** | `opt.rs:1919-2147` | **Missing** | `NEW` (P1). Proves non-wrapping addresses, strips redundant `UMin` clamps, redundant alignment `And` masks, overflow `IULT` checks, and composes `Trunc`/`ZExt`/`SExt` chains emitted by console address lowering. |
| **`IDIOMS` (`retype_float_joins`, `bitfield_extract` → `ubfe/ibfe`, `fold_quad_derivatives`, `countbits` lane-count)** | `opt.rs:1518-1915` | **Missing** | `NEW` (P1). `retype_float_joins` (`:1792-1915`) converts connected `i32` Phi/Select components fed exclusively by `bitcast f32→i32` back to `f32`, eliminating huge chains of `bitcast`s across VGPR joins (direct SASS register/move win). `bitfield_extract` emits native DXIL `ubfe`/`ibfe` (`tertiary.i32` 51/52). `fold_quad_derivatives` converts whole-quad `quadReadLaneAt` differences to `derivFineX/Y`. |
| **`DOM_LOADS` (cross-block dominating raw SRV reuse)** | `opt.rs:3523-3551` | **Missing** (VIctory `LOADS` only reuses within one block) | `NEW` (P2). Reuses dominating raw SRV loads across basic blocks within the same write-free memory region. |
| **`FIXED` (`place_descriptors`, `is_host_table_read`, `hoist_heap_handles` to LCA)** | `opt.rs:3484-4006, 7698-7870` | **Partial** (VIctory tags `Tag::Pure` for host metadata buffers in `bitcode.rs:26`, `merge()` CSEs dominated loads, but lacks sibling LCA hoisting `hoist_heap_handles`) | `COMPLEMENTARY` (P1). `hoist_heap_handles` (`:7698-7870`) hoists duplicate uniform `createHandleFromHeap`/`annotateHandle` chains across sibling if/else branches to their LCA dominator. Note: adapt `place_descriptors` to VIctory's `SLOT_TABLE_STRIDES`/`SLOT_STRIDES`/`SLOT_VIEW_ADDRESSES` instead of VODKA's `SLOT_TABLES`/`SLOT_SHIFTS`. |
| **`fold_simple_diamonds` (OceanDrive `73a5cfdb78`)** | `opt.rs:4597-4743` | **Missing** | `NEW` (P2). Folds small (≤4 pure insts) 2-arm diamonds containing `Extract` or `slt(x, 0)` into branchless `select`s. Useful after `place_descriptors` / `LICM` hoists loads out of guard diamonds. |
| **`simplify_select_trees`** | `opt.rs:5584-5760` | **Partial** (VIctory handles simple select identities in `simplify`, not tree factoring) | `NEW` (P1). Collapses `select(c1, select(c2, a, b), b) → select(c1 & c2, a, b)`, `select(c1, a, select(c2, a, b)) → select(c1 | c2, a, b)`, and factors common outer `select`/`and`/`or` out of both arms. |
| **`fold_uniform_wave_reads` + `collapse_invariant_wave_waterfalls` + `rewrite_interval_scan_loops`** | `opt.rs:6278-7693` | **Missing** in `opt.rs` (VIctory tracks waterfalls at IR level in `resource.rs`) | `NEW` (P2). `wave_uniform_set` + `fold_uniform_wave_reads` eliminates redundant `waveReadLaneFirst` on uniform values AND clears `nonUniformIndex` on uniform `createHandleFromHeap` (while preserving `keep_nu` on `getDimensions` handles for RDNA4!). `collapse_invariant_wave_waterfalls` collapses 64-iter scalarization spinloops that escape IR waterfall elimination. |
| **CFG Simplification (`#3758`)** | VODKA `opt.rs:4806-5193` vs VIctory `opt.rs:3437-3671` | **Already present** in VIctory, with RDNA4 `getDimensions` guard (`:3522-3533`) | `COMPLEMENTARY` (P2). Port VODKA's O(N) trampoline path compression (`dest[cur]`), trampoline cycle-breaker (`state == 1`), `t != 0` guard, `can_single_thread` critical-edge guard (`:5031`), and `phi_marks` generation counter — while **keeping** VIctory's `getDimensions` coalescing barrier (`opt.rs:3526-3533`)! |
| **RDNA4 `size_view_handle` (`#1723`)** | VODKA `lower.rs:9901` + `opt.rs:4216-4252` (`heap_index_kinds`) | **Partially present**: VIctory has `emit/lower/amd.rs:19` (`size_view_handle`) + `simplify_cfg` block split, **missing `heap_index_kinds` in `merge()`** | `COMPLEMENTARY` (P1). Without `heap_index_kinds` (`opt.rs:4216-4252`), VIctory's `merge()` can CSE the index SSA value shared between a uniform buffer load and `size_view_handle`'s non-uniform `createHandleFromHeap`, re-exposing `amdxc64+0x861b9f` on RDNA4. 30-line addition to `merge()`. |
| **Compiler Speedups (`InstSet` open-addressed CSE + `Writer::with_capacity` + `record_bytes`)** | `opt.rs:134-410`, `bitcode.rs:1090-1100` | VIctory uses `HashMap<Key, V>` (allocates `Vec<V>` per `Call`/`Gep` key) and `chars(s)` allocating `Vec<u64>` per string | `VODKA-BETTER` (P2). Zero-allocation CSE hash table + pre-sized bitcode writer significantly reduces shader translation CPU time / compile stutters. |
| **`USER_ZERO` black/flashing texture fix (`#2811`)** | VODKA `shader.rs:261`, `lower.rs:2818-2828, 4954-4969`, `draw.rs:3603`, `shader_cache.rs:193` | **Missing** | **`NEW` (P0 — Critical NVIDIA bugfix!)** See C1 slot collision section below! |
| **`CB_SHADER_MASK` compact PS exports (`#3260`)** | VODKA `native.rs:108, 273, 667`, `lower.rs:347-375` | **Missing** (`crates/victory-shader/src/emit/lower.rs:14525` only does direct `o.row == Some(n)`) | **`NEW` (P1 — Mirror makeup / compact MRT fix!)** Parse `PS_CB_SHADER_MASK = 0x13c` in `native.rs` and add `color_outputs()` in `lower.rs`. |

---

### 2. CRITICAL C1 Slot Collision Caught for `USER_ZERO` (`#2811`)

In `vodka-main/crates/larp-shader/src/emit/shader.rs:261`:
```rust
pub const USER_ZERO: u32 = 0x10a;
```
**DO NOT COPY `0x10a` INTO VICTORY!**
In VIctory (`crates/victory-shader/src/emit/shader.rs:207` and `crates/victory-shader/tests/slots.rs:60`):
- `USER_GROUPS_Y` **ALREADY OCCUPIES `0x10a`** (used by `SLOT_WAVE_SCRATCH` dispatches in `crates/victory-gpu/src/draw.rs:2960`).
- `USER_RTAS` occupies `0x10b..=0x10e` (C2 HWRT).
- `tests/slots.rs:127` explicitly asserts that `0x107` (`QUAD_MASK` reservation) and `0x10f` (`GROUP_BASE` reservation) remain free!

**Safe VIctory Allocation & Recipe for `USER_ZERO` (`#2811`):**
1. **`crates/victory-shader/src/emit/shader.rs`**: Define `pub const USER_ZERO: u32 = 0x110;` (disjoint from all existing codes and preserving `0x107` and `0x10f`). Re-export from `emit/mod.rs`.
2. **`crates/victory-shader/tests/slots.rs`**: Add `("USER_ZERO", USER_ZERO)` to `OURS_USER` and verify `our_slots_are_disjoint_within_each_class` + `the_free_numbers_are_free` pass.
3. **`crates/victory-shader/src/emit/lower.rs`**: In `user_at()` (when `host_nvidia()` is true and stage is graphics — `Vs | Ps | Gs | Ms`, NOT `Cs`), lazily load `self.host_word(RootType::Other(USER_ZERO), 0, 0)` with re-entrancy guard `user_zero_loading`, and emit `row = Bin::Add(row, zero)` before `cbufferLoadLegacy.i32` so NVIDIA's DXIL→SASS backend cannot fold the constant row and return stale root constants on mesh-shader pipelines (drivers 566–621, RTX 20–50).
4. **`crates/victory-gpu/src/draw.rs:2191`**: Handle `kind == victory_shader::emit::USER_ZERO => return 0;` right beside `USER_GROUPS_Y`.
5. **B1 Cache Key (`crates/victory-shader/src/emit/lower.rs` `host_settings()` / `emit/mod.rs:610`)**: Confirm `u32::from(host_nvidia())` is included in `host_settings()` (currently `emit/mod.rs:610-616` only feeds `host_max_wave()`, `host_rdna()`, `atomic_sub_loops()`, etc. — add `host_nvidia()` so NVIDIA and AMD caches never cross-contaminate!).

---

### 3. Root-Cause Audit: `bitcode.rs` Line 872 (`"assertion left != right failed: use of a void value"`)

- **Current line numbers:** Line **872** in VIctory base commit `82ecc73` is now line **1181** in `crates/victory-shader/src/emit/bitcode.rs` (`assert_ne!(id, u32::MAX, "use of a void value");`). VODKA has the **exact same assertion** at `vodka-main/crates/larp-shader/src/emit/bitcode.rs:1318`. VODKA did **not** remove it.
- **Why it fires:** `ids` is initialized to `u32::MAX` (`bitcode.rs:1164`) and populated ONLY for non-void instructions present in `layout` (`live` phis + `body` of reachable, non-folded blocks). Thus `ids[i] == u32::MAX` fires BOTH for actual void values **and** for any non-void `V::Inst(i)` whose defining block was unreachable, emptied, or removed without rewriting its uses!
- **What VIctory already fixed since `82ecc73`:** Commits `360e693` and `e8b3b84` added `Module::settle_meets()` (`bitcode.rs:539`) and `self.follow(b)` in `terminate()` / `from`, fixing pre-split block references from Wave64 half-meets.
- **Remaining bug STILL present in BOTH VIctory and VODKA `opt.rs`:**
  - In `prune()` (`crates/victory-shader/src/emit/bitcode/opt.rs:3415-3426`), `incoming.retain(|&(_, from)| reached[from])` ONLY executes if `prune()` itself folded a constant `CondBr` (`if !changed { return false; }`).
  - If an unreachable block `u` ALREADY existed (from `lower.rs` or `simplify_cfg`), `drop_dead_insts()` (`opt.rs:3719-3722`) empties `u.body.clear(); u.phis.clear();` **without stripping `(v_in_u, u)` from reachable blocks' `Op::Phi` incoming lists**!
  - `bitcode.rs:write()` then visits the reachable `Phi`, evaluates `abs(v_in_u)` → `ids[v_in_u] == u32::MAX` → **panics with `"use of a void value"`**!
- **Concrete Fix Recipe:**
  1. In `crates/victory-shader/src/emit/bitcode/opt.rs` `drop_dead_insts()` (right after `let reached = self.reached();`, BEFORE marking live values), strip unreachable incoming edges from all reachable blocks' phis:
     ```rust
     for (b, blk) in self.blocks.iter().enumerate() {
         if !reached[b] { continue; }
         for &p in &blk.phis {
             if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
                 incoming.retain(|&(_, from)| reached[from]);
             }
         }
     }
     ```
  2. In `crates/victory-shader/src/emit/bitcode.rs:1181`, split the assertion message so void-type bugs vs unemitted/unreachable-def bugs are immediately distinguishable:
     ```rust
     assert_ne!(
         id,
         u32::MAX,
         "use of {} instruction %{i} (ty {:?})",
         if self.is_void(self.insts[i as usize].ty) { "void" } else { "unemitted/unreachable" },
         self.types[self.insts[i as usize].ty.0 as usize]
     );
     ```

---

### 4. `bitcode/pairs.rs` (37 KB — 2-Lanes-Per-Thread Wave64 → Wave32)

- **What it does (`vodka-main/crates/larp-shader/src/emit/bitcode/pairs.rs`):** For LDS-free Wave64 compute shaders (`group % 64 == 0`, `lds_dwords == 0`) on Wave32 hosts (NVIDIA), halves the thread group size (`[group / 2, 1, 1]`) and rewrites the DXIL module so each Wave32 lane `n` executes BOTH console lane `n` and console lane `n + 32`. One host Wave32 = one full console Wave64: **zero LDS exchange, zero group barriers, zero `MEETING_POLLS` spin-waits**.
- **Comparison with VIctory:** VIctory currently translates Wave64 CS on NVIDIA via `emit/wave.rs` (symbolic equivalence), `emit/lds.rs` (LDS exchange + group barriers), and `emit/lower/pair.rs` (two-host-wave spin-wait meetings with `SLOT_PAIR_MISSES` timeout fallback). `bitcode/pairs.rs` is a **genuine `COMPLEMENTARY` P2 optimization** for LDS-free multi-wave compute shaders (e.g., tiled shadow/light kernels) that eliminates barrier/spin-wait overhead.
- **B1 Cache Integration:** Register `emit/bitcode/pairs.rs` in `victory_shader::scoped_sources()` (`SCOPED_LANE_PAIRS`), gated in `rules_for()` on `wave64_cs && host32 && threads >= 64 && threads % 64 == 0 && lds_bytes == 0` (0% cache invalidation on graphics/mesh/LDS shaders).

---

## V3.2 — Accuracy & Visual Bug Fixes (`bitcode.rs`, `lower.rs`, `rayquery.rs`, `by_hash/*`)

### 1. Item-by-Item Code Verification

1. **`#3251` `rcp_quantized` / `rcp_rounded` (4×4 water & glass SSR squares on NVIDIA) — `NEW` (P0, S):**
   - **VIctory (`crates/victory-shader/src/emit/lower.rs:10225-10231`):** Emits bare `Bin::SDiv(1.0, a)` for `v_rcp_f32` / `v_rcp_iflag_f32`. On NVIDIA, DXIL `1.0 / a` compiles to `MUFU.RCP` (~1–2 ULP error). When fed into `ceil(w * rcp(w / 2))` or `floor`/`trunc`/`cvt_u32`, 1 ULP error causes off-by-one integer quantization → visible 4×4 block artifacts on water/glass SSR.
   - **VODKA (`vodka-main/crates/larp-shader/src/emit/lower.rs:6011-6106, 16242-16341`):** `rcp_quantized(inst)` walks forward through type-neutral passthroughs and up to `RCP_QUANT_DEPTH` carrier ops (`RCP_CARRIERS`: mul/mad/fma/mac); ONLY if it reaches a quantizer (`RCP_QUANTIZERS`: `v_ceil/floor/trunc/rndne/fract/cvt_*_f32`), it emits `rcp_rounded(a, r)` (integer mantissa residual step bringing `r` to exact round-to-nearest while preserving 0/denormals/Inf/NaN). Zero runtime cost on all non-quantized reciprocals!
   - **Recipe:** Port `RCP_QUANTIZERS`, `RCP_CARRIERS`, `RCP_EXP_MAX`, `rcp_quantized()`, `rcp_rounded()`, and unit tests `rcp_tests` directly into `crates/victory-shader/src/emit/lower.rs`, called in the `"v_rcp_f32" | "v_rcp_iflag_f32"` arm (`:10225`).

2. **`fract() < 1.0` Clamp — `NEW` (P1, S):**
   - **VIctory (`crates/victory-shader/src/emit/lower.rs:10241`):** Emits bare `dx.op.unary.f32(22, a)` (`Frc`) with NO upper clamp. On GCN/RDNA, `v_fract_f32(-1e-8)` returns `0x3F7F_FFFF` (strictly `< 1.0`); on NVIDIA, `Frc(-1e-8)` can return `1.0`, breaking LUT/foam indexing.
   - **VODKA (`vodka-main/crates/larp-shader/src/emit/lower.rs:6114-6121`):** `Lower::fract(a, 1.0, f32::from_bits(0x3f7f_ffff))` computes `over = cmp(OGE, r, 1.0); select(over, 0x3f7f_ffff, r)` — critically comparing against `1.0` (distinct from `0x3f7f_ffff`) so NVIDIA does NOT fold it into `FMNMX` and swallow NaN! (Check `v_fract_f16` as well: threshold `1.0`, `below_one = f32::from_bits(0x3f7f_c000)` / half `0x3BFF`.)

3. **Water Foam Fix (`v_mul_legacy_f32` `0*Inf/NaN→0` + `strict_fp_insts` backward cone) — `OURS-BETTER`:**
   - **VIctory (`crates/victory-shader/src/emit/lower.rs:4649-4690`, `bitcode.rs:1257`):** VIctory ALREADY emits exact D3D9 `legacy_mul` (`a == 0 || b == 0 ? 0 : a * b`, with bounded-finite proof shortcut on RDNA) AND NEVER emits LLVM `fast` (`0x1f` = `nnan ninf nsz arcp`) flags on `Op::Bin`!
   - **Why VODKA needed `strict_fp_insts` (`vodka-main/.../bitcode.rs:499-635, 1401`):** VODKA's own `fast_fp` (`0x1f`) and `FAST_MUL_LEGACY` broke `PS_FoamIntensity` (`log2(0.0)*0.25 → exp2(-Inf)`) and `ShallowWaterSim` (`1.0/0.0` + `isSpecialFloat` NaN checks).
   - **Conclusion:** VIctory does **not** suffer this bug. Only port `strict_fp_insts` + `may_be_non_finite` if VIctory later chooses to adopt opt-in `fast_fp` / `contract_non_strict_fmad` for ALU throughput.

4. **`#3531` `idle_lds_reads` (`CS_CullWaterPatchesUsingCalmingInfo`) — `OURS-BETTER`:**
   - **VODKA (`by_hash/idle_lds_reads.rs`):** Clamps LDS reads only for 28 hardcoded shader hashes (adding `0xcbf9b65f2249ba96` and `0xbad01f53f53248e5` in `#3531`).
   - **VIctory (`crates/victory-shader/src/emit/lower.rs:6606-6645`, `lower/analysis.rs:235`):** `VICTORY_LDS_BOUNDS` is **ON globally for ALL shaders** (exempting only the face-network shaders in `by_hash/face_programs.rs`), clamping out-of-bounds indices to `title_lds_dwords - 1`, returning `0` on OOB reads, and dropping OOB writes! Both `#3531` shaders are already protected automatically.

5. **Unfused `v_mad` / `v_mac` (skin/clothing Z-fighting) — `EQUIVALENT`:**
   - **VIctory (`crates/victory-shader/src/emit/lower.rs:10189-10192, 10200-10206`):** Already emits unfused `Bin::Mul` + `Bin::Add` for `v_mac_f32`, `v_mad_f32`, `v_madak_f32`, `v_madmk_f32`, and only emits `fmad` for true fused `v_fmac_f32` / `v_fma_f32`.

6. **`RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES` (`0x200`) in `rayquery.rs` — `EQUIVALENT`:**
   - **VIctory (`crates/victory-shader/src/emit/rayquery.rs:44, 142, 248, 617`):** Already identical to VODKA (`vodka-main/crates/larp-shader/src/emit/rayquery.rs:39`), setting `RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES` (`0x200`) on all inline ray queries + comprehensive DXIL validation tests (`:560-923`) that VODKA does not have.

7. **`SHIFT_STRUCTURE` (`shows_structure`) — `SKIP`:**
   - **VODKA (`emit/shader.rs:61-70`):** Marks `SLOT_SHIFTS` (`t253`) with `0x80` exclusively so decompiled replacement shader `shaders/replace/trace_shadow_rays.hlsli` can test whether a dynamic `ResourceDescriptorHeap` slot holds a TLAS before tracing it.
   - **VIctory:** Has no `SLOT_SHIFTS` (`t253` is free in C1) and no decompiled HLSL replacements; C2 HWRT (`emit/sites/plan.rs` + `emit/rayquery.rs`) binds validated host TLASes on dedicated root SRVs `SLOT_RTAS` (`t245..=t248`).

### 2. Complete `by_hash/*` Comparison (VODKA 15 Modules vs VIctory 7 Modules)

| VODKA `by_hash/*` Module | Entries / Purpose | VIctory Equivalent | Verdict |
|---|---|---|---|
| `ordered_views.rs` | 10 hashes of `PS_PedTexturedCutOutTint_Zero` (ROVs) | General `ordered_section(p)` POPS analysis (`lower.rs:236, 12910`) | **`OURS-BETTER`** |
| `idle_lds_reads.rs` | 28 hashes clamping OOB LDS reads (`#3531`) | Global `lds_bounds()` (`lower.rs:6606`, exempts only `face_programs.rs`) | **`OURS-BETTER`** |
| `chosen_samplers.rs` | 40 hashes with branch-picked immediate samplers | General `sampler_phi_choice()` (`lower.rs:13207-13352`) | **`OURS-BETTER`** |
| `exchanged_adds.rs` | 1 hash (`CS_BeginUpdate`) cmpxchg loop for negated LDS atomic add | General `Module::atomic_subtracts()` (`bitcode.rs:688-741`) | **`OURS-BETTER`** |
| `counted_views.rs` | 1 hash reading buffer record count from descriptor dword 2 | General `descriptor_data.rs` (`getDimensions`) | **`OURS-BETTER`** |
| `bounded_scalar_reads.rs` | 2 hashes (`#3259` mirror makeup blur) opting out of `BYTES_IN_HEAP` | Bounded per-slot `raw_twin()` (`lower.rs:9084`) | **`OURS-BETTER`** |
| `rules.rs` (`swizzle_exec` + `unread`) | 1 hash for `ds_swizzle_b32` inactive lanes + 6 RT resolve unread edges | General `src_lane_active()` for ALL `ds_swizzle_b32` (`lower.rs:6524-6539`) | **`OURS-BETTER`** |
| `code.rs` (52 KB) + `defrag_scan.rs` (4.6 KB) | Binary GFX10 machine code replacements (e.g., `POPS_NOTHING_TO_WAIT_FOR` copying title code!) | General POPS + `emit/lds.rs` + `emit/water_tile_append.rs` (1 container) | **`SKIP` (Rule #1 violation!)** |
| `alike.rs`, `batched_lane_reads.rs`, `half_wave_lds.rs`, `own_barriers.rs`, `stripped_gone.rs`, `whole.rs`, `LOOPS_OPEN` (9 tiled shadow CS) | Wave64→Wave32 per-hash routing tables (`Rule::WaveWide`, `LanePairs`, `LocalWaves`, `STRIPPED_GONE`) | VIctory's `by_hash/{wide_groups, wide_skip, write_only, last_resort, unfolded, face_programs, water_tile}.rs` + `emit/lds.rs` + `emit/own_bits.rs` + `emit/lower/pair.rs` | **`COMPLEMENTARY`** (only relevant if porting `bitcode/pairs.rs` for LDS-free tiled shadow CS) |

> **Asset Policy Note:** `vodka-main/crates/larp-shader/src/emit/by_hash/code.rs:9-45` embeds literal words copied from the title's `PS_PedTexturedCutOutTint_Zero` machine code (`"The words are those of the title's code but the nine marked"`). Never port `code.rs` into VIctory — it directly violates `docs/asset-policy.md` Rule #1.

---

## V3.3 — GIMZZY Compiler Passes (`f16native.rs`, `interphigh.rs`, `meshcounts.rs`, `meshexact.rs`, `LARP_MESH_EDGE_FLAGS`)

1. **`interphigh.rs` (`LARP_INTERP_HIGH_HALF`) — `OURS-BETTER` (SKIP):**
   - **Code evidence:** `crates/victory-shader/src/emit/lower.rs:12548-12564` ALREADY implements `omod` → `clamp` → `to_f16` → `write_half` (honoring `op_sel[3]`) **unconditionally** — the comment literally cites `VIctory e29391f`! VODKA wrapped VIctory's fix behind a switch and telemetry tally.
2. **`LARP_MESH_EDGE_FLAGS` (`corner_index_mask`) — `OURS-BETTER` (SKIP):**
   - **Code evidence:** `crates/victory-shader/src/emit/lower.rs:14746` ALREADY masks corner vertex indices with `0x1FF` unconditionally (stripping edge flag bits 9, 19, 29), whereas VODKA leaves `0x3FF` unless `LARP_MESH_EDGE_FLAGS=1` (`vodka-main/.../emit/mod.rs:1124-1131`).
3. **`f16native.rs` (`LARP_F16_NATIVE`) — `OURS-BETTER` (`SKIP`):**
   - **Code evidence:** VODKA's `f16_short` (`lower.rs:5724`, 19–24 ops) only replaced VODKA's 43-op pure-integer `f16_emulated`. VIctory's `round_half()` (`crates/victory-shader/src/emit/lower.rs:4455-4521`, backed by `SCOPED_ROUND16`) ALREADY emits **1 single instruction** (`dx.op.legacyF32ToF16`) in `Mode::Default` (99%+ of f16 ops!), **7 ops** for `f16_toward_zero` (`Mode::Explicit(3)` / `v_cvt_pkrtz`), and **24 ops** for exact RNE `f16_nearest` (`Mode::Explicit(0)` / `VICTORY_F16_NEAREST=1`). Porting `f16_short` would be a **regression** on default & RTZ sites.
4. **`meshexact.rs` + `meshcounts.rs` (`LARP_MESH_EXACT`) — `NEW` (P1, M):**
   - **What it fixes:** In VIctory (`crates/victory-shader/src/emit/lower.rs:5911-5943`), EVERY mesh shader emits `setMeshOutputCounts(mesh.max_vertices, mesh.max_primitives)` in the entry block and pre-culls all `max_primitives` triangles — forcing the GPU primitive assembler to allocate & discard maximum meshlet output even for partially filled or empty meshlets.
   - **How VODKA works (`meshexact.rs:123-221`, `meshcounts.rs:24-186`):**
     - Finds the single `s_sendmsg(GS_ALLOC_REQ = 9)` instruction, traces `m0 = s_or_b32(vertices, s_lshl_b32(primitives, 12))` (through `s_mov_b32` copies) to prove `vertices` and `primitives` are computed outside the thread-0 request block `a`.
     - Computes `d = idom[a]`, verifies `d` dominates every export block, is not in a loop, has no early-exit before it, and runs in all lanes.
     - At `d`'s exit (`mesh_counts_at`), clamps `(v, p)` to `(max_vertices, max_primitives)`, calls `setMeshOutputCounts(v, p)`, pre-culls only primitives `< p`, and guards vertex/primitive/index writes (`emit_indices` + `mesh_check_primitive`) against `(v, p)`.
   - **B1 Cache & C1 Slot Recipe for VIctory:**
     - Port ONLY `MeshExact::Off` and `MeshExact::Live` (skip `Report`/`Verify` GPU buffer `mesh_report_slot()` so zero extra view-heap slots are touched!). Default `VICTORY_MESH_EXACT=1` (or opt-in first to verify, then default ON).
     - Add `emit/meshexact.rs` and `emit/meshcounts.rs` to `victory_shader::scoped_sources()` (`SCOPED_MESHEXACT`, `SCOPED_MESHCOUNTS`), gated in `emit/by_hash.rs:rules_for()` on `program.stage == Some(HwStage::Ms)` (tag 22 + 23), and update `tests/sources.rs`.
     - **Cache Impact:** **0% invalidation** on VS/PS/CS shaders; invalidates only mesh shaders (`HwStage::Ms`).

---

## V3.4 — Shader-Level Post-Processing Toggles (`emit/postfx.rs` + `aim_vignette`)

### 1. Mechanism & Rule #1 Audit

`vodka-main/crates/larp-shader/src/emit/postfx.rs` (993 lines, 39.6 KB) is **100% Rule #1 compliant** — zero hardcoded shader hashes, zero game assets, pure GFX10 instruction pattern matching + synthetic unit tests:

| Toggle | Env Var (VIctory) | Mechanism & Pattern Matched | Files Patched |
|---|---|---|---|
| **Vignette** | `VICTORY_VIGNETTE=0` | GFX10 4-insn window in `PS`: `s_buffer_load_dwordx4 s[d:d+3], _, 544` + `s_waitcnt` + `s_cmp_eq_u32 s[d+3], 0` + `s_cbranch_scc1 +83` (`0xbf85_0053`) → `s_branch +83` (`0xbf82_0053`). Pre-filter: `len <= 16384` & contains `"Composite"`. | `PS_Composite*`, `PS_LateComposite` |
| **Dark Screen Edges** (`gradient`) | `VICTORY_DARK_EDGES=0` | Dual matcher (composite + bilateral exposure grid, preventing grid-block artifacts at bright/dark sky borders!): (1) `PS`: `s_buffer_load_dwordx16` @ `0x290` & `0x2d0`, 6 one-word `v_mul_legacy_f32` (3 vertical lerps on `v5`, 3 horizontal on `v4`) → multiply by inline `1.0` (`0xf2`). (2) `CS` (`ComputeLuminanceBilateralGrid`): 6 `v_mul_legacy_f32` lerps on sampled color → multiply by `1.0`. | `PS_Composite*`, `CS_ComputeLuminanceBilateralGrid` |
| **Depth of Field** (`dof`) | `VICTORY_DEPTH_OF_FIELD=0` | `PS | CS`: `s_mov_b32 s<d>, -23.0` (`0xc1b8_0000`) + `v_med3_f32 coc, x, (0 | s<d>), 23.0` (`0x41b8_0000`) → `v_mov_b32 coc, 0` + 2× `s_nop`. Pre-filter: `CoC`/`DOF`/`Composite`/`TileDownsample`/`Downsample8x8`. | CoC, DoF, TileDownsample, DOFAware TAA, Composites |
| **Heat Haze** (`heat_haze`) | `VICTORY_HEAT_HAZE=0` | Dual matcher: (1) `PS_EarlyComposite_HeatHaze_*`: 11-insn window from `s_buffer_load_dwordx2 @ 0x118` to `s_cbranch_vccnz +rel16` → `s_branch +rel16` (exports undistorted UVs). (2) `CS_*ApplyDiffusionInScattering_HeatHaze`: `v_cmpx_lt_f32 ..., 1e-5` (`0x3727_c5ac`) + 6-insn `if/else` guard → forces all lanes into the zero-haze `if` path while keeping atmospheric sky scattering intact. | EarlyComposite HeatHaze + Scattering HeatHaze CS |
| **Aim & Speed Vignette** (`aim_vignette`) | `VICTORY_AIM_VIGNETTE=0` | **NOT a shader patch!** Executable patch in `apps/larp/src/hooks.rs:2261` + `crates/larp-game/src/hooks.rs:2095` (`SPOTMETER_aiming` at `title+0x49_6aaf` and `SPOTMETER_fast` at `title+0x49_6b47`: verifies 9/12-byte guard signature, patches `jne rel8` `0x75` → `jmp rel8` `0xEB`). Allowed by `docs/asset-policy.md` ("per-build offsets... byte-pattern signatures"). **Zero shader cache impact!** | `apps/victory/src/run.rs` (exe load-time patch) |

### 2. B1 Shader Cache Keying Verification (0% Invalidation When Default ON!)

- In VODKA (`vodka-main/crates/larp-gpu/src/shader_cache.rs:236-245, 349-375`):
  - The 4 flags (`KEEP_DEPTH_OF_FIELD`, `KEEP_VIGNETTE`, `KEEP_DARK_EDGES`, `KEEP_HEAT_HAZE`) are **NOT** in `SWITCHES` / global `build()`.
  - When all 4 are ON (default), `postfx_strips(container)` immediately returns `Strips::default()` without even scanning the container, and `postfx_key(rules, strips)` returns **`rules` unchanged** → **0% cache invalidation!**
  - When any toggle is OFF, `postfx_strips_for(container, asked)` inspects only containers matching the cheap ASCII pre-filter; ONLY shaders where a patch actually matches receive a distinct `postfx_key(rules, strips)` digest and run `with_postfx_strips(strips, || translate(c))` → **per-program invalidation (~15–30 shaders only!)**.
- **VIctory B1 Enhancement:**
  1. Register `emit/postfx.rs` in `victory_shader::scoped_sources()` (`SCOPED_POSTFX`) instead of core `sources()`, and feed `SCOPED_POSTFX` inside `postfx_key` (or `rules_for` when `strips.any()`). After initial hookup (one-time `emit/mod.rs` + `shader_cache.rs` call site), any future edit to `emit/postfx.rs` causes **0% invalidation** for every untouched shader!
  2. Call `postfx::apply(&mut native);` in `crates/victory-shader/src/emit/mod.rs:808` (right after finding `native`, before `water_tile_append` / `spill::build`), and note: VIctory has no `by_hash::code_rules` (no machine-code patches), so `ruled()` is only needed to skip `water_tile_append::CONTAINER_ID` (`c.digest == water_tile_append::CONTAINER_ID`).
  3. Expose the 5 toggles in `apps/victory-launcher` (Post-Processing tab/section), all defaulting to ON (`true`).

---

## V3.5 — `shader_replace.rs` & `shaders/replace/` Policy Audit

### 1. Verdict on `(a)` Committing `shaders/replace/` — **HARD `SKIP` (FORBIDDEN)**

Direct automated inspection of `vodka-main/shaders/replace/` against `docs/asset-policy.md` and `xtask/src/policy.rs`:

- **Inventory:** **184 files**, **45,089,732 bytes (43.00 MiB)**:
  - `108` `.hlsl` files, `6` `.hlsli` headers, `64` `.views` files, `5` `.interface` files, `1` `README.md`.
- **Violation 1 — `docs/asset-policy.md` Rule #1 (Absolute prohibition):**
  - `vodka-main/shaders/replace/README.md:248` explicitly confirms: *"Some files here are the translation itself turned into HLSL (`dxil-spirv`, `SPIRV-Cross`) with its bindings restored."*
  - `docs/asset-policy.md:11-15` strictly forbids: *"shaders ... anything derived from those: converted assets, decompiled or disassembled code, shader dumps."* Committing these would require rewriting git history (`git filter-repo`).
- **Violation 2 — `xtask/src/policy.rs` `MAX_FILE_SIZE` (1 MiB = 1,048,576 B):**
  - **12 `.hlsl` files exceed 1 MiB**, up to **3,083,965 B (2.94 MiB)**:
    - `ffd9788ba9fec033.compute.hlsl` (3.08 MB), `1250dc0656b3c091.compute.hlsl` (2.95 MB), `fb515ca95d694c18.compute.hlsl` (2.82 MB), `7ec122fc9eedf367.compute.hlsl` (2.21 MB), `a41f0b553a07e79d.compute.hlsl` (2.09 MB), `813783478ebb80e6.compute.hlsl` (1.95 MB), `534b3645dd344ab2.compute.hlsl` (1.86 MB), `693d1d787d4a22eb.compute.hlsl` (1.74 MB), `221925bf9ed4e06e.compute.hlsl` (1.72 MB), `22f3f0f74693bff9.compute.hlsl` (1.29 MB), `c2d3fdeffa839418.compute.hlsl` (1.13 MB), `43ce3255529b200a.compute.hlsl` (1.05 MB).
- **Violation 3 — `xtask/src/policy.rs` `ALLOWED_EXTENSIONS`:**
  - **69 files** use disallowed extensions: **64 `.views`** files and **5 `.interface`** files.

### 2. Verdict on `(b)` Runtime `shader_replace.rs` Mechanism — **`SKIP`**

Even stripped of all repository assets (loading user-supplied external `.dxil` files at runtime), porting `vodka-main/crates/larp-gpu/src/shader_replace.rs` into VIctory is **counterproductive and should be `SKIP`ped**:
1. **Fundamental C1 Slot & Descriptor ABI Incompatibility:** VODKA's replacement contract (`shaders/replace/README.md:51-132`) hardcodes VODKA-specific `space1` registers and heap layouts that **directly collide** with VIctory's C1 registry (`crates/victory-shader/tests/slots.rs`):
   - `SLOT_RTAS`: VODKA `t248..=t251` vs VIctory `t245..=t248`
   - `t252`: VODKA `SLOT_TABLES` vs VIctory `SLOT_TABLE_STRIDES`
   - `t253`: VODKA `SLOT_SHIFTS` vs VIctory free (VIctory uses `raw_twin`, not `BYTES_IN_HEAP` + `SLOT_SHIFTS`!)
   - `u252`: VODKA `SLOT_RT_COUNTS` vs VIctory `SLOT_MEET` (`SLOT_RT_COUNTS` is `u247` in VIctory)
   - `USER_RTAS`: VODKA `0x105..=0x108` vs VIctory `0x10b..=0x10e` (`0x105` is `USER_ROOT_ADDRESS+1` in VIctory!)
   - `USER_GROUP_BASE`: VODKA `0x104` vs VIctory `USER_ROOT_ADDRESS = 0x104`
   Therefore, **no community VODKA `.dxil` pack can ever run on VIctory anyway**.
2. **Maintenance Hazard & Driver Regressions:** VODKA's own `RETIRED` list (`shader_replace.rs:297-322`) had to disable **20** shipped replacements after they caused vertex explosions (`#16`), bypassed `#2811 USER_ZERO` causing black objects / red foliage flicker / tree model swapping (`#109/#123/#31/#63/#80`), and broke nightclub fog (`#663/#675`).
3. **VIctory Already Covers Its Legitimate Use Cases Cleanly:**
   - HWRT inline ray queries are handled generically by VIctory's C2 HWRT (`emit/sites/plan.rs` + `emit/rayquery.rs`).
   - Blackwell `CS_ShadowRenderTiledCascades` `ptxas` OOM (`-Od` policy) is ALREADY ported into VIctory as B12 (`crates/victory-shader/src/emit/by_hash.rs:53-159`, `shadow_od_policy`).
   - All remaining wins belong in the general compiler (`opt.rs`, `meshexact`, `rcp_rounded`, `USER_ZERO`, `CB_SHADER_MASK`), not hand-maintained per-hash HLSL overrides.

---

## Recommended Implementation Order (Minimizing Cache Invalidations)

1. **Batch 1 — Core Compiler Correctness & Perf Epoch (1 single cache rebuild, P0/P1):**
   - `V3.1a` `USER_ZERO = 0x110` (`#2811` NVIDIA black/flashing objects) + `tests/slots.rs` + `draw.rs` + `host_nvidia()` in `host_settings()`.
   - `V3.1f` `drop_dead_insts` unreachable phi-arm pruning + `bitcode.rs:1181` diagnostic split.
   - `V3.2a` `rcp_quantized` + `rcp_rounded` (`#3251` 4×4 SSR/water squares on NVIDIA).
   - `V3.2b` `Lower::fract` `< 1.0` clamp (`0x3f7f_ffff`).
   - `V3.1b` `PS_CB_SHADER_MASK` (`0x13c`) + `color_outputs()` (`#3260` mirror makeup).
   - `V3.1d` Core `opt.rs` upgrades: `heap_index_kinds` (`#1723`), `INT_RANGE`, `IDIOMS` (`retype_float_joins` + `ubfe/ibfe`), `coalesce_raw_loads` + `narrow_raw_loads` (`#142`), `hoist_heap_handles`, `simplify_select_trees`, `fold_uniform_wave_reads`, O(N) `simplify_cfg` (preserving VIctory's RDNA4 `getDimensions` guard!), `InstSet` CSE + `Writer::with_capacity`, plus `#222` red-smoke regression test.
2. **Batch 2 — B1 Scoped Mesh Exact Counts (P1, mesh shaders only):**
   - `V3.3a` `emit/meshexact.rs` + `emit/meshcounts.rs` registered in `scoped_sources()`, gated on `HwStage::Ms` in `rules_for()`.
3. **Batch 3 — B1 Scoped Post-Processing Toggles (P2, 0% default invalidation):**
   - `V3.4` `emit/postfx.rs` (`SCOPED_POSTFX` + `postfx_key`) + `aim_vignette` exe patch in `apps/victory/src/run.rs` + 5 toggles in `apps/victory-launcher`.
4. **Batch 4 — Optional B1 Scoped `bitcode/pairs.rs` (P2, LDS-free Wave64 CS on Wave32 only):**
   - `V3.1g` Benchmark on tiled shadow / light compute shaders before enabling by default.
