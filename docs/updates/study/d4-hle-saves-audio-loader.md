# Domain D4 Audit Report — Audio, DirectStorage, Codecs, Async Background Saves, HLE & Loader

Audited `vodka-main/` (v0.7.0) and `larp-main/` (v1.3.x) against our current working tree (`crates/victory-{hle,loader,formats,core,gpu,game}`, `apps/victory`, `xtask/src/policy.rs`). All `OURS-BETTER` invariants (`dstorage.rs` lock-free `OnceLock` handle pool, `bcpack.rs` L1-strip + SWAR + BC2 + AVX2 Phase 3, `xma.rs` `end` bit clamp, `audio.rs` `VICTORY_AUDIO_LOCK`, `dsp.rs` atomic `Status` + silence short-circuit, `runtime.rs` Win10-safe EcoQoS) and policy rules (`xtask/src/policy.rs`: no `.c`/`.h`/`.mk` files) verified.

---

## Summary Table

| # | Item | Verdict | Priority | Key Upstream Sources | Key Target Files |
|---|------|---------|----------|----------------------|------------------|
| 1 | Async Background Saves + `#886`/`#528`/`#942` | **UPSTREAM-BETTER** | **P0** | `vodka-main/.../xgamesave.rs`, `xgamesave/{order,layout,async_tests}.rs` | `crates/victory-hle/src/modules/xgamesave.rs`, `kernel.rs`, `lifecycle.rs` |
| 2a | Audio Mixer Lock Release on No Output (`#930`/`#211`) | **NEW** | **P0** | `vodka-main/.../larp-game/src/hooks.rs:1990-1997`, `larp-main/.../hooks.rs:2213-2226` | `crates/victory-game/src/hooks.rs`, `apps/victory/src/{hooks,run}.rs` |
| 2b | Spatial Audio Endpoint Fallback (`#3179`/`#3794`) | **NEW** | **P1** | `vodka-main/.../spatial_fallback.rs`, `larp-game/src/hooks.rs:1981-1989` | `crates/victory-hle/src/spatial_fallback.rs`, `crates/victory-game/src/hooks.rs`, `apps/victory/src/{hooks,run}.rs` |
| 2c | `LARP_DSP_REVERB=0` Dry Bypass + 1024-pt R2C/C2R FFT + AVX2/FMA CMAC | **COMPLEMENTARY** | **P1** | `larp-main/.../dsp.rs:44-70,261-265`, `dsp/{convolution,fft}.rs` | `crates/victory-hle/src/modules/dsp.rs`, `dsp/convolve.rs` |
| 2d | `audio.rs` Hardening (`Arc<Backing>`, `DecoderContext`, XMA Carry, `ApuHeapGetState`) | **COMPLEMENTARY** | **P1** | `larp-main/.../audio.rs:60-89,395-511,647-716,821-895,1489-1623` | `crates/victory-hle/src/modules/audio.rs`, `crates/victory-formats/src/xma.rs` |
| 2e | `apu.rs` Rate Conversion (`DECODE_CONVERT_OPUS`/`CONVERT_PCM`) | **COMPLEMENTARY** | **P2** | `larp-main/.../apu.rs:36-56,177-185,354-450+` | `crates/victory-hle/src/modules/apu.rs` |
| 3 | `xasync` `#4913` Guard + `pending_with` UAF Fix + `pending_status`/`background` | **UPSTREAM-BETTER** | **P0** | `vodka-main/.../xasync.rs:68-120,235-256,420-441,558-580,847-1133`; `larp-main/.../xasync.rs:1007-1018,1224-1338` | `crates/victory-hle/src/modules/xasync.rs` |
| 4a | DirectStorage `#827` Archive Retry + Short Adler-32 Recovery + `#820` Replay | **NEW** | **P0** | `vodka-main/.../dstorage/inflate_cache.rs:138-320`, `dstorage.rs:1258-1445` | `crates/victory-hle/src/modules/dstorage/inflate_cache.rs`, `dstorage.rs` |
| 4b | DirectStorage `Lanes::submit` Capacity Retention | **UPSTREAM-BETTER** | **P1** | `larp-main/.../dstorage.rs:985` | `crates/victory-hle/src/modules/dstorage.rs:1668` |
| 4c | DirectStorage `dstorage/destinations.rs` | **SKIP** | **SKIP** | `larp-main/.../dstorage/destinations.rs:1-112` | N/A (no host streaming pager caller) |
| 4d | `LARP_DSTORAGE_STAGING_MB` | **OURS-BETTER** | **P2** | `larp-main/.../dstorage.rs:246-269` | `crates/victory-hle/src/modules/dstorage.rs:377-390` |
| 5 | Cached `VirtualQuery` + VEH-Safe `memcheck.rs` | **NEW** | **P1** | `larp-main/.../memcheck.rs:1-472` | `crates/victory-hle/src/memcheck.rs` + HLE hooks |
| 6 | Parachute Recovery Guard (`LARP_PARACHUTE_GUARD=1`) | **NEW** | **P1** | `vodka-main/.../parachute_guard.rs:1-228`, `crash.rs:376-381`, `run.rs:247-249` | `crates/victory-loader/src/parachute_guard.rs`, `crash.rs:474`, `apps/victory/src/run.rs` |
| 7 | SSE4a `insertq` Native Thunk (`LARP_PATCH_INSERTQ`) | **UPSTREAM-BETTER** | **P2** | `larp-main/.../console_insn/insertq_thunk.rs:1-513` | `crates/victory-loader/src/console_insn.rs:146-250` |
| 8 | Window-Close Clean Shutdown (`!IsWindow` + `WM_CLOSE` + `closes_game_window`) | **UPSTREAM-BETTER** | **P0** | `vodka-main/.../lifecycle.rs:171-262`, `larp-gpu/src/host.rs:15460-15471,15864-15900` | `crates/victory-hle/src/modules/lifecycle.rs:615,791-827`, `crates/victory-gpu/src/host.rs:16008-16021` |
| 9a | `LARP_WAIT_SPIN_US` | **EQUIVALENT** | **P2** | `larp-main/.../waits.rs:56-79` | `crates/victory-hle/src/modules/waits.rs:32-58` |
| 9b | `LARP_TITLE_MEMORY=title\|process` (`XMemGetWorkingSetStatistics`) | **NEW** | **P1** | `larp-main/.../xmem.rs:40-86,236-369`, `modules/mod.rs:45-70` | `crates/victory-hle/src/modules/xmem.rs:3051-3090`, `modules/mod.rs` |
| 9c | `switch.rs` Env Switch Parser (`asked`, `unquoted_once`, non-UTF16-safe) | **NEW** | **P2** | `larp-main/crates/larp-core/src/switch.rs:1-160` | `crates/victory-core/src/switch.rs`, `lib.rs` |
| 9d | `fast-bcpack = "=0.2.0"` | **OURS-BETTER** | **SKIP** | `larp-main/Cargo.toml:41`, `larp-formats/src/bcpack.rs` | `crates/victory-formats/src/bcpack.rs` (keep ours!) |
| 9e | `larp-opus` & `larp-deflate` (bundled C sources) | **SKIP** | **SKIP** | `vodka-main/crates/{larp-opus,larp-deflate}/` | Policy violation (`xtask/src/policy.rs:19-22`) |

---

## Key Implementation Blueprints (D4)

- **P0 Batch A (Data Integrity & Clean Exit):**
  1. `xasync.rs`: Merge `vodka-main`'s `TaskCallback::{AsyncWork,Background}`, `pending_status()`, `WorkGuard::release()`, `Pool::submit` spawn-before-push + `larp-main`'s `Arc<PendingData>` `pending_with` UAF fix + `FlatBytes`, preserving our `Monitors`, `zeroed(block)`, universal `Call.queue` pinning, and ABA-safe `XAsyncGetResult`.
  2. `xgamesave`: Add `xgamesave/{order.rs, layout.rs, async_tests.rs}`; move `submit_async` off the calling thread into FIFO `Order`; add `BLOB_COUNT`, reparse-point checks (`#886`), streaming `copy_flushed`, privacy-safe `#942` warnings, legacy migration quarantine, and shutdown/console-ctrl flush (`drain_saves`).
  3. Clean Window Shutdown: Track `SHOWN_IN` + `closes_game_window(hwnd, msg, wparam)` in `victory-gpu/src/host.rs`, drop `presenter` lock BEFORE calling `lifecycle::window_gone()` (eliminating `std::process::exit(0)` crash on `!IsWindow`), intercept both `WM_CLOSE` and `WM_SYSCOMMAND/SC_CLOSE`, and call `drain_saves()` in `end_title`.
- **P0 Batch B (Runtime Stability):**
  4. `audio_mix_unlock` (`#930`/`#211`): Patch `0x526_7747` (`0F 84 AE 05 00 00` -> `0F 84 32 05 00 00`, verifying 30-byte `tail` at `0x526_7C7F`) on Series X 1.0.2.1 so no-output mixer path unlocks `+0x4B40`.
  5. DirectStorage `#827` + `#820`: `Entry::Replay` on cache-miss inflate failure + `#[cold] recover()` reading via `entry.files.first`, verifying `.rpf` 64 KiB short Adler-32 trailer (`<= 4B`, clamped to EOF) with full checksum check. Keep lock-free `OnceLock` handle pool untouched!
- **P1 Batch:**
  6. `dstorage.rs:1668`: `lane.unsubmitted.drain(..)` capacity retention.
  7. `dsp.rs` + `dsp/convolve.rs`: `VICTORY_DSP_REVERB=0` dry passthrough + 1024-pt R2C/C2R FFT + AVX2/FMA 16-bin CMAC (preserving async worker pool, atomic `Status`, silence short-circuit, `VICTORY_DSP_GAIN`).
  8. `spatial_fallback.rs`: Stereo + physical-endpoint fallback on `SpatialAudioInit` (`0x1E7_F580`) failure.
  9. `audio.rs` + `xma.rs`: `Arc<Backing>` `HeapSlice`, `ApuHeapGetState`, `DecoderContext` snapshot/merge, XMA overlap carry (`Carry` / `CARRY_TAG`), preserving `VICTORY_AUDIO_LOCK`, 2 workers, 60 ms lead, `try_lock` refill, `VoiceBuffers`, 50 ms `dry_since`.
  10. `memcheck.rs`: 5 s / 64-region cached `VirtualQuery` + VEH-guarded `rep movsb` for safe title-pointer reads/writes in HLE hooks.
  11. `parachute_guard.rs`: Opt-in `VICTORY_PARACHUTE_GUARD=1` VEH recovery for Series X 1.0.2.1 (`0x3de5cea`).
  12. `VICTORY_TITLE_MEMORY=title|process`: Opt-in reservation walker in `xmem.rs`.
- **P2 Batch:** `insertq_thunk.rs` (Intel portability), `victory-core/src/switch.rs`, `VICTORY_DSTORAGE_STAGING_MB` `u128` clamp, `waits.rs` `u128` clamp.
