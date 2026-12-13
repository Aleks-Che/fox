# Domain D3 Audit: Shader Compiler & Visual Quality Fixes (`larp-main` v1.3.x & `vodka-main` v0.7.0 vs `crates/victory-shader/`)

**Target Hardware/OS:** Windows 10 22H2 x64, NVIDIA RTX 4080 Super (Ada, wave32) / secondary RTX 5090 (Blackwell, wave32).
**Policy Baseline:** `docs/asset-policy.md` Rule #1 & `xtask/src/policy.rs` (zero game-derived HLSL dumps or verbatim game instruction streams; allowed: general compiler code/passes, hashes, offsets, interop constants, synthetic tests, and programmatic in-place rewrites with zero embedded title bytes like `emit/water_tile_append.rs`).
**C1 Slot Registry (`crates/victory-shader/tests/slots.rs`):** `USER_GROUPS_Y = 0x10a`, `USER_RTAS = 0x10b..=0x10e`, `USER_ZERO = 0x110`; **`0x107` and `0x10f` remain 100% FREE**.
**OURS-BETTER Invariants Preserved:** Alias-aware `LOADS`/DSE, RAR `BARRIERS`, natural-loop `LICM`, 1-op `legacyF32ToF16`, 1-op native `IDP4A` `dot4AddPacked.i32`, `minmax.rs` `MinMaxNonzero`/`Med3Clamp`, `wave_base`/`wave_wide_vote` partial-wave64 handling, and `WIDEST = 1 << 20` single-dispatch wide indirect X on NVIDIA/AMD.

---

## Executive Priority Summary

| # | Item | Policy Status | Cache Impact | Verdict | Priority |
|---|------|---------------|--------------|---------|----------|
| 1a | Local RT Shadow Sample Allocation (`#3958` grainy columns) | **POLICY-BLOCKED** (4 HLSL dumps) | N/A | **SKIP** (DXC-only bug on decompiled HLSL) | **SKIP** |
| 1b | Shadow-Mask Atlas bit layout (`#2806` 16x16 square blocks) | **POLICY-BLOCKED** (7 HLSL dumps + 2 coupled `code.rs` patches) | N/A | **SKIP** | **SKIP** |
| **2a** | **Sun Shadow Pyramid Point-Sample Rounding** (`rounded_point_samples.rs`) | **POLICY-OK** | **CORE-EPOCH** + **SCOPED** table | **NEW** — fixes non-POT sun-shadow 16x16 dark ground tiles on NVIDIA | **P0** |
| **2b** | **`rayquery::clamp_tmin` + `order_key`** (`#893` / `larp#4550`) | **POLICY-OK** | **SCOPED** (`SCOPED_RAYQUERY`) | **UPSTREAM-BETTER** — fixes negative-`tmin` UB & FTZ subnormal compare | **P1** |
| **2c** | **`image_get_lod` 1D/2D Array Spatial VGPR Count** (`gfx10/fields.rs`) | **POLICY-OK** | **CORE-EPOCH** | **NEW** (correctness bugfix for `a16`/NSA/`v254..255`) | **P1** |
| **2d** | **`v_cndmask_b32` Output Clamp / Omod** (`emit/lower.rs`) | **POLICY-OK** | **CORE-EPOCH** | **NEW** (correctness bugfix: currently drops `v.clamp`/`v.omod`) | **P1** |
| **3** | **Ultra GI Striped Reflections** (`#902`, `larp#5225`, 4 shaders) | Programmatic in-place rewrite + `LDS_BYTES`: **POLICY-OK** (verbatim `code.rs` **BLOCKED**) | **SCOPED** (4 shaders only) | **NEW** — clean in-place rewrite (`reflection_fullres.rs`, zero title bytes) | **P1** |
| 4a | Rewritten Tiled Shadow HLSL (`#939`, `#5603`) | **POLICY-BLOCKED** | N/A | **SKIP** (keep existing B12 `SHADOW_TILED_CASCADES` Blackwell opt-0 guard) | **SKIP** |
| **4b** | **Tiled Shadows `STRIPPED_GONE` + `LOOPS_OPEN` + NVIDIA `922e1d0ee1e19a85` LanePairs** | **POLICY-OK** | **CORE-EPOCH** + **SCOPED** tables | **NEW** — fixes skipped-loop stalls & half-wave filter mismatches | **P1** |
| 5a | Fog Tile Bounds (`fog_tile_bounds.rs`, `022eb4531da1421b`) | In-place rewrite: **POLICY-OK** (verbatim **BLOCKED**) | **SCOPED** (1 shader) | **NEW** (minor odd-grid edge polish) | **P2** |
| 5b | 4K Indirect Lighting Dispatch Limit (`#502`/`#601`/`#904`) | **POLICY-OK** | NONE | **OURS-BETTER** (`WIDEST = 1 << 20`, keeps `0x10f` free!) | **SKIP** |
| **6a** | **`guarded_facts.rs`** (Two-polar `(T, F)` lattice) | **POLICY-OK** | **CORE-EPOCH** | **UPSTREAM-BETTER** — upgrades `simplify_guarded_uses` | **P1** |
| 6b | `dot.rs` (`v_dot4_i32_i8` float FMA) | **POLICY-OK** | NONE | **OURS-BETTER** (1-op native `IDP4A` `dot4AddPacked.i32`) | **SKIP** |
| **6c** | **`perm.rs`** (`v_perm_b32` const-simplify + `log2` `v_movrels_b32` tree) | **POLICY-OK** | **CORE-EPOCH** once, then **SCOPED** (`SCOPED_PERM`) | **UPSTREAM-BETTER** | **P1** |
| **6d** | **`BARRIER_IN_WIDE` Deadlock Guard** (`emit/mod.rs`) | **POLICY-OK** | **CORE-EPOCH** | **NEW** (critical multi-wave GPU TDR deadlock fix) | **P0** |
| **6e** | **`collapse_invariant_wave_waterfalls`** (`opt.rs`) | **POLICY-OK** | **CORE-EPOCH** | **NEW** — collapses invariant `waveReadLaneFirst` waterfall loops | **P1** |
| **6f** | **`contract_non_strict_fmad`** + **`legacy_mul` normal-const** + **`v_max/min` `same_fsrc` clamp** | **POLICY-OK** | **CORE-EPOCH** | **NEW** — clean NVIDIA FP32 ALU savings | **P2** |
| **6g** | **`gfx10::Words` inline stack decode + flat `Vec` walk** | **POLICY-OK** | **CORE-EPOCH** | **UPSTREAM-BETTER** (~99% fewer decode allocs; keep cached `name`!) | **P2** |
| **6h** | **`scope::with_cell` unwind-safe thread-local RAII** | **POLICY-OK** | **CORE-EPOCH** | **UPSTREAM-BETTER** | **P2** |
| — | `rewrite_interval_scan_loops`, `scalar_scc`, `scalar_codes`, `tail_tests`, `interphigh`, `f16native`, `trips.rs`, `loops.rs`, AMD-only switches | **POLICY-OK** | NONE | **EQUIVALENT / OURS-BETTER / SKIP** | **SKIP** |

---

## Single Batched Core-Epoch Implementation Plan

All core shader improvements (2a, 2c, 2d, 4b, 6a, 6c, 6d, 6e, 6f, 6g, 6h) plus scoped wins (2b `rayquery`, 3 `reflection_fullres.rs` + `lds_bytes.rs`, `SCOPED_PERM`) land together in **one** coordinated pass so the user only ever pays **one** core cache bump while keeping `0x107`/`0x10f` free and 100% `xtask policy` compliance.
