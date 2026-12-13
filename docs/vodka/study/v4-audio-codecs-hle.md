# Domain V4 Comparative Code Audit: Audio, Codecs, DirectStorage & HLE Stability

> **Scope:** Source-level comparative audit between **VODKA v0.6.3** (`vodka-main/`) and **VIctory** (branch `windows10`, `crates/victory-hle`, `crates/victory-formats`, `crates/victory-loader`, `crates/victory-gpu`, `apps/victory`).
> Every finding below is verified directly from Rust source code, checked against **Windows 10** API availability and **`xtask/src/policy.rs`** repository rules.

---

## Executive Summary

| Item ID | Feature | Verdict | Priority | Effort | Cache Impact | Target Files in VIctory |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **V4.1a** | XMA thread `TIME_CRITICAL` + MMCSS `"Pro Audio"`, 2-worker round-robin decode, split `(voice, ring)` locks, non-blocking `try_lock()` refill, 60 ms lead buffer, pooled `VoiceBuffers`, 50 ms `dry_since` hold, APU checked bounds | `VODKA-BETTER` | **P0** | **M** | None | `crates/victory-hle/src/modules/audio.rs` |
| **V4.1b** | x86-64 MXCSR FTZ+DAZ (`0x8040`) on title, HLE callback, XMA, APU & DSP threads | `NEW` | **P0** | **S** | None | `crates/victory-hle/src/modules/kernel.rs` (or new `placement.rs`), `audio.rs`, `apu.rs`, `dsp.rs`, `xasync.rs`, `lifecycle.rs`, `apps/victory/src/run.rs` |
| **V4.1c** | Thread priority cap (`2..14 -> +1` on `<=12T`, preserving `>=15`) + `SetProcessPriorityBoost` opt-in | `COMPLEMENTARY` | **P1** | **S** | None | `crates/victory-hle/src/modules/kernel.rs` |
| **V4.1d** | Async Opus decode worker pool (`apu.rs`), pooled `OpusDecoder`, TLS PCM scratch, `owed: AtomicU32` event fix | `VODKA-BETTER` | **P0** | **M** | None | `crates/victory-hle/src/modules/apu.rs` |
| **V4.1e** | Async DSP convolution workers (`MAX_IN_FLIGHT=2`, pooled buffers) + faster split-slice/unrolled FFT (`dsp.rs` + `dsp/convolve.rs`) | `COMPLEMENTARY` | **P1** | **M** | None | `crates/victory-hle/src/modules/dsp.rs`, `crates/victory-hle/src/modules/dsp/convolve.rs` |
| **V4.2a** | XMA codec speedups (2-level O(1) VLC, precomputed `quant_table()`, `PacketCursor` + `read_frame_into_with_cursor()`, unrolled IMDCT stage 2/4) | `VODKA-BETTER` | **P0** | **M** | None | `crates/victory-formats/src/xma.rs` |
| **V4.2b** | BCPack decoder: merge VODKA's 2×8-wide AVX2 Phase 3 rANS decode into VIctory's superior L1-strip + SWAR + BC2 + BC7 decoder | `COMPLEMENTARY` | **P1** | **M** | None (bit-exact) | `crates/victory-formats/src/bcpack.rs` |
| **V4.2c** | Deflate (`larp-deflate` vs `zlib-rs 0.6.8`) & Opus (`larp-opus` vs `opus-pure 0.2.4`) | `SKIP` (C vendoring) / `EQUIVALENT` (Rust crates) | **P3** | **S** | None | `Cargo.toml` (keep `zlib-rs` & `opus-pure`; C vendoring forbidden by `xtask/src/policy.rs`) |
| **V4.3a** | Per-worker `ReOpenFile` handle pool (`#3951`) | `OURS-BETTER` | **P3** | — | None | `crates/victory-hle/src/modules/dstorage.rs` (already lock-free `OnceLock` pool) |
| **V4.3b** | In-RAM 16-sharded CLOCK zlib working-set cache (`inflate_cache.rs`) | `NEW` | **P1** | **S** | RAM only (no disk cache) | `crates/victory-hle/src/modules/dstorage.rs`, new `dstorage/inflate_cache.rs` |
| **V4.3c** | Persistent BCPack decoded-result disk store (`dstorage/store.rs`, exact 48 B keys `#1549`) | `NEW` | **P2** | **M** | New `cache/dstorage/` dir | `crates/victory-hle/src/modules/dstorage.rs`, new `dstorage/store.rs`, `apps/victory/src/run.rs` |
| **V4.3d** | 4 DirectStorage priority classes (`Realtime=2` `#4014`), RAM-capped workers & `MAX_HOL_BYPASS=4` scheduler cap | `VODKA-BETTER` | **P1** | **S** | None | `crates/victory-hle/src/modules/dstorage.rs` |
| **V4.3e** | `IDStorageFile` lifetime pinning (`#5461`) & unrun mip-read cleanup (`#2231`) | `EQUIVALENT` (`#5461`) / `SKIP` (`#2231`) | **P3** | **S** | None | `crates/victory-hle/src/modules/dstorage.rs` (tiny drop-order polish only) |
| **V4.3f** | `xasync.rs` lifetime pinning (`#5490`) & `XTaskQueueTerminate` / `XAsyncGetStatus` / `XAsyncGetResult` race & deadlock fixes (`#2217`, `#2287`) | `COMPLEMENTARY` | **P0** | **M** | None | `crates/victory-hle/src/modules/xasync.rs` |
| **V4.3g** | `xmem.rs` placeholder coalescing (`MEM_COALESCE_PLACEHOLDERS`) + page-by-page fallback (`#2392`) | `VODKA-BETTER` | **P1** | **M** | None | `crates/victory-hle/src/modules/xmem.rs` |
| **V4.4a** | Load-time `CLZERO` loop patching (`CPUID` check, `iced-x86` decoder, 14 aligned zero-stack leaf thunks) alongside VIctory's lazy `CLWB`/`MONITORX`/`SSE4a` + unaligned fallback | `COMPLEMENTARY` | **P1** | **M** | None (patched in RAM at load) | `crates/victory-loader/src/console_insn.rs`, `crates/victory-loader/src/windows.rs` |
| **V4.4b** | In-game language override (`VICTORY_GAME_LANGUAGE` -> `GetUserDefaultLocaleName` & `XPackageGetUserLocale`, 13 languages) | `NEW` | **P2** | **S** | None | `crates/victory-hle/src/modules/kernel.rs`, `crates/victory-hle/src/modules/xpackage.rs` |
| **V4.4c** | Display-sleep guard (`SetThreadExecutionState`), headless window exit guard (`IsWindow` `#96`), & console-close pipeline cache save | `EQUIVALENT` (sleep) / `NEW` (window guard + ctrl-c cache save) | **P1** | **S** | Protects pipeline cache | `crates/victory-gpu/src/host.rs`, `crates/victory-hle/src/modules/lifecycle.rs`, `crates/victory-hle/src/modules/gameinput.rs`, `apps/victory/src/run.rs` |
| **V4.4d** | Dual-CCD L3 cache-domain pinning (`RelationCache`, X3D V-Cache & 8C/16T CCD0 binding) + `CreateThread` / `SetThreadAffinityMask` hooks | `COMPLEMENTARY` | **P1** | **M** | None | `crates/victory-hle/src/modules/kernel.rs` (or `placement.rs`), `crates/victory-gpu/src/cores.rs` |
| **V4.4e** | `xgamesave.rs` save-slot identity check & blob-completeness validation before pruning older versions (`d522834`, `4a13f4b`) | `COMPLEMENTARY` | **P0** | **S** | Save-file safety (no format break) | `crates/victory-hle/src/modules/xgamesave.rs` |
| **V4.4f** | `PROCESS_POWER_THROTTLING_EXECUTION_SPEED` (EcoQoS opt-out) in `runtime.rs` | `OURS-BETTER` | **P3** | — | None | `crates/victory-hle/src/runtime.rs` (already Win10-safe + `VICTORY_EFFICIENCY_MODE` + test) |

---

## Policy & Platform Baseline

1. **`xtask/src/policy.rs` (`lines 19–28`)**:
   - `ALLOWED_EXTENSIONS = ["rs", "toml", "md", "txt", "lock", "yml", "yaml", "json", "hlsl", "hlsli", "ps1", "cmd", "sh", "py", "bat"]`.
   - `EXCEPTIONS = ["crates/victory-formats/src/bcpack-tables.bin"]`.
   - **Consequence:** Vendoring C/C++ source trees (`.c`, `.h`, `.mk`, `COPYING` — as VODKA does in `third-party/libdeflate-1.27` and `third-party/opus-1.5.2`) **fails `cargo xtask policy`**. Any native code must either remain pure Rust (preferred) or come from an external crates.io dependency (like `mimalloc = "0.1.52"` already in VIctory's root `Cargo.toml:42`).
2. **Windows 10 Compatibility**:
   - All Win32 APIs recommended for porting (`AvSetMmThreadCharacteristicsW`, `SetThreadPriority`, `SetProcessPriorityBoost`, `GetLogicalProcessorInformationEx(RelationCache)`, `MEM_COALESCE_PLACEHOLDERS` / `VirtualFree(MEM_RELEASE | MEM_COALESCE_PLACEHOLDERS)` [Win10 1803+], `SetThreadExecutionState`, `IsWindow`, `GetUserDefaultLocaleName`, SSE2 `stmxcsr`/`ldmxcsr`) are natively supported on **Windows 10** without Win11-only requirements.
   - Win11-specific `PROCESS_POWER_THROTTLING_EXECUTION_SPEED` is already handled Win10-safely in VIctory `crates/victory-hle/src/runtime.rs:233–302`.

---

## V4.1 — Audio Crackling Cure (GIMZZY v3.0.0 + LarpCity)

### Code-Level Comparison

#### 1. XMA Hardware Decoder Emulation (`audio.rs`) — Verdict: `VODKA-BETTER` (P0, M)
- **Thread priority & MMCSS (`LARP_AUDIO_PRIORITY`)**:
  - **VIctory** (`crates/victory-hle/src/modules/audio.rs:830–870`): Spawns a **single** thread (`victory-xma`) at `THREAD_PRIORITY_HIGHEST` (`2`), with **no MMCSS** registration.
  - **VODKA** (`vodka-main/crates/larp-hle/src/modules/audio.rs:409–427, 1044–1056`): Sets `THREAD_PRIORITY_TIME_CRITICAL` (`15`) AND dynamically loads `avrt.dll!AvSetMmThreadCharacteristicsW("Pro Audio")` (falls back cleanly if `avrt.dll` fails; fully Win10-compatible).
- **2-Worker XMA Decode (`#2458`) + Round-Robin Fair Pumping**:
  - **VIctory** (`audio.rs:631–655, 874–891`): Single worker drains ALL writable blocks of voice `0` before moving to voice `1`. Under heavy voice counts (explosions/traffic/dialogue), high-index voices starve and crackle.
  - **VODKA** (`audio.rs:764–800, 1035–1082`): Spawns `XMA_WORKERS = 2` threads strided `(worker..len).step_by(workers)` woken specifically via `wake_decoder_slot(index)`, pumping **1 block per voice per round** (`rounds < 64`).
- **Lock Contention, Split `(voice, ring)` Locks & Non-Blocking `try_lock()` Refill (`LARP_XMA_REFILL`)**:
  - **VIctory** (`audio.rs:488, 607–628, 1048–1065`):
    - Stores `Mutex<Option<Voice>>` as one coarse lock per slot. When the title's `TIME_CRITICAL` audio mixer calls `advance_read()`, it **blocks** behind the XMA worker if that voice is mid-decode!
    - `submit()` (`audio.rs:1048–1065`) holds `state(this)` mutex across `xma_command(...)`, stalling `pop_message`/`message_count` while commands run.
  - **VODKA** (`audio.rs:530–535, 723–758, 1243–1263`):
    - Splits each slot into `Slot { voice: Mutex<Option<Voice>>, ring: Mutex<RingState> }` and drops `state(this)` before running `xma_command`.
    - In `advance_read()` (`audio.rs:733–753`), after advancing the ring's `read` pointer under `slot.ring`, it calls `slot.voice.try_lock()`: if the worker isn't decoding that voice right now and `voice.pending` already holds a full decoded block from the lead buffer, it copies PCM straight into the freed ring block **without ever blocking the mixer thread**.
- **60 ms Decoded-Ahead Lead Buffer (`LARP_AUDIO_BUFFER_MS`)**:
  - **VIctory**: Zero decode-ahead (`audio.rs:696–711` decodes strictly on demand when ring space opens).
  - **VODKA** (`audio.rs:399–404, 831–839`): Even when the hardware ring is full, each worker decodes up to 2 frames ahead per turn until `voice.pending.len() >= sample_rate * lead_ms / 1000 * channels` (default `60` ms, clamped `0..=250`). Absorbs CPU spikes and scheduler jitter.
- **Pooled `VoiceBuffers` & Zero-Alloc Frame Reads**:
  - **VIctory** (`audio.rs:723, 749, 758`): Allocates fresh `VecDeque::new()` on enable, `Vec::with_capacity` for PCM + `xma::read_frame()` allocating a brand-new `Vec<u8>` on **every single frame**, and `Vec::new()` inside `flush()`.
  - **VODKA** (`audio.rs:299, 429–455, 660–665, 719, 981`): Pools `VoiceBuffers = (VecDeque<i16>, Vec<i16>, Vec<u8>)` in a mutex pool (`BUFFERS`, capacity 64, pre-sized 8192 / 1024 / 2048), reuses them across enable/disable, and passes `&mut voice.frame_scratch` into `xma::read_frame_into_with_cursor()`.
- **50 ms `dry_since` Underrun Hold (`LARP_XMA_HOLD_MS`)**:
  - **VIctory** (`audio.rs:720–732`): On the very first empty `valid == 0` poll, immediately flushes remaining partial samples and **resets the XMA decoder** (wiping MDCT overlap state -> audible pop/click whenever streaming I/O is 1 ms late).
  - **VODKA** (`audio.rs:910–950`): Signals `INPUT_INVALID` to the title immediately so it refills the packet, but holds MDCT overlap & partial block for `50 ms` (`dry_since`) before flushing and setting `voice.ended = true`; if the title refills before 50 ms elapses, decoding resumes seamlessly with zero MDCT discontinuity.
- **Ring Wrap Bugfix**:
  - **VIctory** (`audio.rs:615, 677, 694`, unit-tested at `lines 1226–1384`) **ALREADY FIXED** modulo wrap on `read`/`write` indices — `EQUIVALENT` to VODKA's `RingState::advance_block` / `publish`.
- **APU Checked Bounds (`#1127`)**:
  - **VIctory BUG** (`audio.rs:316`): `offset + len <= size` is **unchecked `usize` addition** (can wrap on crafted/corrupt offsets), and `audio.rs:678–679` computes `(context.get(7) as usize + write as usize * BLOCK_BYTES) as u32` (silently truncating `u32` wrap!).
  - **VODKA** (`audio.rs:199–213, 887`): Uses `offset.checked_add(len).is_some_and(|end| end <= size)` (`heap_range_fits`) and `context.get(7).checked_add(write.checked_mul(BLOCK_BYTES as u32)?)?`.
- **VIctory Unique Strength to KEEP**:
  - `VICTORY_AUDIO_LOCK` (`crates/victory-hle/src/modules/audio.rs:150–264`): calls `VirtualLock` on the APU heap (up to 1 GiB) to eliminate page-fault crackle during long play sessions. VODKA lacks this — **preserve it!**

#### 2. x86-64 MXCSR FTZ+DAZ (`0x8040`, `LARP_DENORMALS`) — Verdict: `NEW` (P0, S)
- **VIctory**: **Zero** MXCSR / FTZ / DAZ code anywhere in the workspace. Subnormal floats in audio DSP filters (reverb tails, decaying IIRs) and game physics/SIMD code trigger x86 microcode assists (~100+ cycles per op) causing audio buffer underruns and frame spikes.
- **VODKA** (`vodka-main/crates/larp-hle/src/modules/placement.rs:416–465`):
  - `console_float_mode()` sets `FTZ_DAZ = 0x8000 | 0x0040` (`0x8040`) via inline asm `stmxcsr` / `ldmxcsr` (matching Zen 2 console default; opt-out via `LARP_DENORMALS=0`).
  - Applied on: title main thread (`apps/larp/src/run.rs:306` -> `title_thread()`), every title-created thread (`placement.rs:582–640` `CreateThread` trampoline `title_start`), HLE callback threads (`xasync.rs:285`, `lifecycle.rs:232`, `gameinput.rs`), XMA workers (`audio.rs:1051`), APU Opus workers (`apu.rs:273`), and DSP workers (`dsp.rs:150`).
  - **Win10 compatibility**: Pure x86-64 SSE2 (`stmxcsr`/`ldmxcsr`), 100% compatible on every x64 Windows 10/11 machine.

#### 3. Thread Priority Preservation & `SetProcessPriorityBoost` (`LARP_PRIORITY_BOOST`) — Verdict: `COMPLEMENTARY` (P1, S)
- **VIctory** (`crates/victory-hle/src/modules/kernel.rs:423–448`):
  - `title_priority()` lifts `IDLE..=LOWEST` (`-15..=-2`) to `BELOW_NORMAL (-1)` (`VICTORY_TITLE_PRIORITIES=0` opt-out) so the title's streaming pager isn't starved by host background threads; leaves `TIME_CRITICAL (15)` untouched.
  - Does **not** cap non-realtime high priorities (`2..14`) on `<=12T` CPUs, and does **not** intercept `SetProcessPriorityBoost`.
- **VODKA** (`vodka-main/crates/larp-hle/src/modules/placement.rs:666–724`):
  - Caps non-realtime priorities (`2..=14`) to `ABOVE_NORMAL (+1)` on `<=12T` CPUs (`LARP_TITLE_PRIORITY_MAX`, preventing high-priority title worker threads from starving host audio/GPU threads — MiniXS `#501`), while **always preserving `>= 15` (`TIME_CRITICAL`)**.
  - Intercepts `SetProcessPriorityBoost` (`placement.rs:666–676`): suppresses `disable = 1` by default (`LARP_PRIORITY_BOOST=0` opt-out) so Windows keeps applying dynamic wake priority boosts to audio/I/O threads.
- **Best synthesis**: Keep VIctory's floor lift (`-15..=-2 -> -1`), add VODKA's `<=12T` ceiling cap (`2..=14 -> +1`, strictly preserving `>= 15`), and add `SetProcessPriorityBoost` interception.

#### 4. Async Opus Decoding (`apu.rs`, `LARP_AUDIO_ASYNC`) — Verdict: `VODKA-BETTER` (P0, M)
- **VIctory** (`crates/victory-hle/src/modules/apu.rs:251–372`):
  - Executes Opus decode **synchronously** inside `XApuEnqueueCommand` while holding the global `connection.state` mutex! Blocks the title's audio submission thread for every single Opus packet.
  - Allocates a fresh `OpusDecoder` on every `OP_ACTIVATE` (no pooling).
  - Allocates a ~46 KiB `vec![0f32; MAX_FRAMES * channels]` **on every single Opus packet** (`apu.rs:338`).
- **VODKA** (`vodka-main/crates/larp-hle/src/modules/apu.rs:201–387, 489–699`):
  - Dispatches per-stream commands (`stream % workers.len()`) to `(cpus / 4).clamp(1, 4)` dedicated `larp-apu-{i}` threads running at `THREAD_PRIORITY_HIGHEST` + `console_float_mode()`.
  - Pools deactivated decoders in `shared.spare: Vec<OpusDecoder>` (`apu.rs:584–589`).
  - Reuses thread-local `PCM` scratch (`apu.rs:514–519`) — zero per-packet heap allocation.
  - Tracks `owed: AtomicU32` (`#3858`, `apu.rs:219, 345–366`) so out-of-order completion across workers never drops a wakeup on the auto-reset `result_event`.
  - Wraps worker execution in `std::panic::catch_unwind` and drains `in_flight` on `XApuDisconnect`.
  - **Keep VIctory's safety check**: `apu.rs:185–189` checks `CreateEventW` for null and returns `E_OUTOFMEMORY` instead of storing a null handle.

#### 5. Async DSP Convolution & FFT Optimization (`dsp.rs` + `dsp/convolve.rs`) — Verdict: `COMPLEMENTARY` (P1, M)
- **Where VODKA is better** (`vodka-main/crates/larp-hle/src/modules/dsp.rs:72–167, 185–425, 616–730`):
  - Async worker pool: `(cpus / 8).clamp(1, 2)` `larp-dsp-{i}` threads at `THREAD_PRIORITY_HIGHEST` + `console_float_mode()`, `MAX_IN_FLIGHT = 2` backpressure (`wait_for_room`), pooled `spare` input-copy `Vec<f32>`, `catch_unwind` recovery, `wait_until_none` on `XDspDeactivate`, leak-safe `XDspDisconnect` if `active != 0`.
  - Faster FFT/convolver (`dsp.rs:185–425`): precomputes flat per-stage twiddle table (`Plan`), unrolls FFT stage 0 (`len=2`) and stage 1 (`len=4`), splits slices in `fft_butterfly_block` for LLVM AVX2 auto-vectorization, pre-allocates `fft_re`/`fft_im` on the heap inside `Convolver`, eliminates `% self.parts` modulo in the partitioned MAC loop via `split_at`, and fuses the gain ramp directly into IFFT output.
- **Where VIctory is better (MUST KEEP!)** (`crates/victory-hle/src/modules/dsp.rs`, `dsp/convolve.rs`):
  - Lock-free atomic `Status` (`AtomicU32`/`AtomicI32`) — VODKA uses raw volatile pointers on shared memory (`dsp.rs:451–460`), risking Rust data-race UB.
  - Multi-threaded `XDspSubmitCommand` ticket serialization (verified by `concurrent_submit_commands_issue_unique_monotonic_tickets`) — VODKA updates `submitted` without cross-thread synchronization!
  - Silence short-circuit (`self.quiet >= self.parts` in `dsp/convolve.rs` skips FFT + MAC completely when input is silent!), trailing zero IR block trimming, `is_finite()` NaN/Inf sanitization, and `VICTORY_DSP_CONVOLVE=0` / `VICTORY_DSP_GAIN` controls.

### Implementation Recipe (V4.1)
1. **FTZ+DAZ helper** (`crates/victory-hle/src/modules/kernel.rs` or new `placement.rs`): add `console_float_mode()` (`stmxcsr`/`ldmxcsr` with `0x8040`, gated by `VICTORY_DENORMALS != "0"`). Call from `apps/victory/src/run.rs` inside `spawn_main` setup, `CreateThread` wrapper, `xasync`, `lifecycle`, `audio`, `apu`, `dsp`.
2. **XMA (`crates/victory-hle/src/modules/audio.rs`)**:
   - Fix `heap_range_fits` (`offset.checked_add(len)`) and `checked_add` on output ring pointer (`#1127`).
   - Split `Slot { voice: Mutex<Option<Voice>>, ring: Mutex<RingState> }`; drop `state(this)` before running `xma_command`.
   - Spawn `XMA_WORKERS = 2` threads (`victory-xma-{i}`) with `THREAD_PRIORITY_TIME_CRITICAL` + dynamic `avrt.dll!AvSetMmThreadCharacteristicsW("Pro Audio")` + `console_float_mode()`, round-robin pumping 1 block/voice/round.
   - Add `VoiceBuffers` pool, `VICTORY_AUDIO_BUFFER_MS` (default `60` ms) lead decode, `slot.voice.try_lock()` immediate refill in `advance_read()`, and `VICTORY_XMA_HOLD_MS` (default `50` ms) `dry_since` hold. Keep `VICTORY_AUDIO_LOCK` intact!
3. **APU (`crates/victory-hle/src/modules/apu.rs`)**: Port VODKA's async worker pool (`VICTORY_AUDIO_ASYNC != "0"`), `shared.spare` `OpusDecoder` pool, TLS `PCM` scratch, `owed: AtomicU32` wakeup accounting, `catch_unwind`, and `in_flight` drain on disconnect. Keep VIctory's `CreateEventW` null check.
4. **DSP (`crates/victory-hle/src/modules/dsp.rs` & `dsp/convolve.rs`)**: Port VODKA's async worker pool (`MAX_IN_FLIGHT = 2`, pooled copy buffers, `wait_until_none`) + precomputed flat twiddles / unrolled stage 0 & 1 / split-slice FFT & modulo-free MAC, while keeping VIctory's atomic `Status`, serialized submit tickets, silence short-circuit, trailing zero IR trimming, and `is_finite()` guard.
5. **Priorities (`crates/victory-hle/src/modules/kernel.rs`)**: Keep VIctory's `-15..=-2 -> -1` floor lift, add `<=12T` `2..=14 -> +1` cap (always preserving `>= 15`), and export `SetProcessPriorityBoost` (`VICTORY_PRIORITY_BOOST != "0"`).

---

## V4.2 — Codec Acceleration (XMA, BCPack, Deflate, Opus)

### Code-Level Comparison

#### 1. XMA Codec (`xma.rs`) — Verdict: `VODKA-BETTER` (P0, M)
Note on file size: VIctory's `crates/victory-formats/src/xma.rs` (69 KB) is larger than VODKA's (53 KB) **solely because VIctory has ~650 lines of unit/fuzz tests** (`lines 1180–1827`). On hot decode paths, **VODKA is substantially faster**:
- **O(1) 2-level VLC decoding**:
  - **VIctory** (`xma.rs:240–263`): Uses `partition_point` binary search on a sorted code array on **every Huffman symbol** — `O(log N)` branch-heavy hot loop.
  - **VODKA** (`vodka-main/crates/larp-formats/src/xma.rs:364–455`): Builds an `11-bit` primary lookup table (`2048` entries) with overflow subtables (`OnceLock`), giving **O(1) single-load decoding** for almost all symbols.
- **Precomputed quantization table**:
  - **VIctory** (`xma.rs:1094`): Calls `10f32.powf(...)` (`libm` transcendentals) inside the inner scalefactor band loop.
  - **VODKA** (`xma.rs:458–466, 1364–1377`): Precomputes `quant_table() -> &'static [f32; 320]` once via `OnceLock`, turning inner-loop `powf` into a single L1 table load.
- **Zero-alloc `PacketCursor` + `read_frame_into_with_cursor()` (`#3828`)**:
  - **VIctory** (`xma.rs:64–120`): `read_frame()` rescans from the start of the packet to reach frame `N` (`O(frames²)` per packet) and allocates a fresh `Vec<u8>` every call.
  - **VODKA** (`xma.rs:79–219, 237–317`): Introduces `PacketCursor` for `O(1)` sequential frame extraction into a caller-provided `&mut Vec<u8>`, plus a faster 32-bit `Cursor::bits()` reader.
- **IMDCT optimizations**:
  - **VODKA** (`xma.rs:1165–1295`): Unrolls `len == 2` and `len == 4` radix-2 butterfly stages in `Rotations::butterflies`, uses exact-sized stack arrays `[0f64; 64/128/256]` instead of fixed max buffers, and splits slices in `imdct_half_inner` and `window_overlap` to eliminate bounds checks and enable vectorization.
- **CRITICAL VIctory safety guard to KEEP**:
  - **VIctory** (`crates/victory-formats/src/xma.rs:653`): Clamps tile bit-end with `end: bits.min(data.len().saturating_mul(8))` to prevent an infinite loop on malformed stereo tile headers. **VODKA (`xma.rs:930`) lacks this clamp!** Preserve VIctory's clamp and all 650 lines of unit/fuzz tests when porting VODKA's speedups.

#### 2. BCPack Texture Decompression (`bcpack.rs`) — Verdict: `COMPLEMENTARY` (P1, M)
Why VIctory's `crates/victory-formats/src/bcpack.rs` is 167 KB vs VODKA's 68 KB:
- **Where VIctory is ALREADY superior (`OURS-BETTER` overall)**:
  1. **Byte-exact BC7 dictionary fix** already present (`bcpack.rs:546–552`).
  2. **Full BC2 support** (`crates/victory-formats/src/bcpack_bc2_tables.rs`, 15 lanes) — VODKA lacks BC2!
  3. **L1-resident 256-block strip streaming** — decodes in 256-block strips directly to destination with **zero 8 MiB `RECORDS` mega-buffer** (VODKA allocates/keeps large per-thread intermediate record buffers).
  4. **SWAR 2-bit / 3-bit block reconstruction** (`swar_add2`, `swar_bc1_code`, `swar_add3`, `swar_bc4_code`, `Ctrl7Meta`) — bit-parallel reconstruction instead of per-pixel scalar loops.
  5. **Stricter rANS tail validation** (`x as u16 == 0`) + comprehensive BC1–BC7 golden test suite (`bcpack_goldens/*`).
- **Where VODKA is faster (the one hot loop to port!)**:
  - In **VIctory** (`bcpack.rs:986–1055`), `fast_rounds_avx2` vectorizes Phase 1 (byte scatter) and Phase 2 (emit), **but Phase 3 (rANS symbol decode) is still scalar 2×-unrolled**!
  - In **VODKA** (`vodka-main/crates/larp-formats/src/bcpack.rs:746–1051`), **Phase 3 is fully vectorized across all 16 lanes in `2 × 8-wide` AVX2**:
    - 16-wide signed `_mm256_cmpgt_epi16` bucket search for rANS symbol lookup.
    - `_mm256_i32gather_epi32` for CDF/frequency lookup.
    - `_mm256_mul_epu32` + `_mm256_mullo_epi32` algebraic identity for 32-bit state update.
    - `pshufb` `BASE_SYM_LUT` symbol extraction.
- **Synthesis**: Port VODKA's `2 × 8-wide` AVX2 Phase 3 rANS kernel into VIctory's `fast_rounds_avx2`, keeping VIctory's 256-block L1 strip streaming, SWAR reconstruction, BC2 support, and BC1–BC7 golden tests (which immediately verify 100% bit-exactness with zero cache impact!).
- **Win10 compatibility**: Gated behind runtime `is_x86_feature_detected!("avx2")` (and Xbox Series titles already require AVX2, enforced by `apps/victory/src/run.rs:38–45`).

#### 3. Deflate (`larp-deflate` vs `zlib-rs`) & Opus (`larp-opus` vs `opus-pure`) — Verdict: `SKIP` (C vendoring) / `EQUIVALENT` (Pure-Rust Crates)
- **What VODKA does**:
  - `vodka-main/crates/larp-deflate/{Cargo.toml, build.rs, src/lib.rs}` compiles vendored C source from `third-party/libdeflate-1.27` via `cc` (falling back to `zlib-rs = "0.6.8"` if disabled).
  - `vodka-main/crates/larp-opus/{Cargo.toml, build.rs, src/lib.rs}` compiles vendored C source from `third-party/opus-1.5.2` via `cc` (falling back to `opus-pure = "0.2.4"` if disabled).
- **`xtask/src/policy.rs` Verdict**:
  - **BLOCKED:** Vendoring `third-party/libdeflate-*` or `third-party/opus-*` introduces hundreds of `.c`, `.h`, `.mk`, `COPYING` files — **all forbidden by `xtask/src/policy.rs:19–22`**.
- **What VIctory ALREADY has** (`Cargo.toml:42–50`, `crates/victory-hle/Cargo.toml`):
  - **Identical pure-Rust crates:** `zlib-rs = "0.6.8"` (runtime AVX2/SSE4.2 SIMD) with thread-local `Inflate` reuse (`crates/victory-hle/src/modules/dstorage.rs:2341–2383`) and `opus-pure = "0.2.4"`, compiled with `lto = "fat"` and `codegen-units = 1`.
- **Recommendation**:
  - **Do NOT vendor C sources.**
  - Once V4.1d moves `opus-pure` onto async `apu.rs` workers and V4.3b adds `inflate_cache.rs` on top of `zlib-rs`, pure-Rust throughput is ample with zero supply-chain/policy risk.
  - If profiling ever demands `libdeflate` speed without violating `xtask policy`, use the crates.io crate `libdeflater` (which compiles via `cc` in Cargo's registry, zero CMake and zero `.c`/`.h` files in our repo — same policy model as `mimalloc = "0.1.52"` already in `Cargo.toml`).

---

## V4.3 — DirectStorage Speedups & HLE Stability

### Code-Level Comparison

#### 1. Per-Worker `ReOpenFile` Handle Pool (`#3951`) — Verdict: `OURS-BETTER` (P3)
- **VIctory** (`crates/victory-hle/src/modules/dstorage.rs:436–545`) **is already superior to VODKA**:
  - Defaults to `Io::Handles` using a **lock-free** `Box<[OnceLock<Option<File>>]>` indexed by `this_thread() % n` (VODKA uses a `Mutex<Vec<File>>` pool that contends under burst I/O).
  - Opens handles with `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE` (avoids Win32 error 32 sharing violations).
  - Also supports `Overlapped`, `Direct`, `GetHandle`, `EnqueueSignal`, `EnqueueSetEvent`, `RetrieveErrorRecord`, `Query`/`Query1`, `PAGE_DESTINATION`, and a 256 MiB global-budget thread-local `Scratch` buffer pool.
- **Action**: Keep VIctory's implementation untouched.

#### 2. In-RAM Zlib Working-Set Cache (`inflate_cache.rs`) — Verdict: `NEW` (P1, S)
- **VODKA** (`vodka-main/crates/larp-hle/src/modules/dstorage/inflate_cache.rs`, 291 lines):
  - 16-sharded CLOCK eviction cache keeping hot zlib-decompressed assets (4 KiB – 4 MiB) in RAM, avoiding repeated disk reads + inflate across fast travel, streaming thrash, and asset reloads.
  - RAM-tiered budget (`GlobalMemoryStatusEx`, Win10-compatible): `>=48 GiB -> 768 MiB`, `>=24 GiB -> 512 MiB`, `>=15 GiB -> 192 MiB`, `<15 GiB -> 0` (overridable via `LARP_INFLATE_CACHE_MB`).
  - Keyed by `(Source::File { generation: u64, offset, bytes } | Source::Memory(blake3::Hash), dst_size)`.
  - Lock-free across I/O & decode (takes shard lock only on lookup/insert).
- **VIctory**: No in-RAM inflate cache.
- **Recipe**: Port `inflate_cache.rs` into `crates/victory-hle/src/modules/dstorage/inflate_cache.rs` (env var `VICTORY_INFLATE_CACHE_MB`), add a monotonic `generation: u64` field to `dstorage::File` on open, and wire lookups/inserts for BOTH `MEMORY` and `PAGE_DESTINATION` zlib requests.

#### 3. Persistent BCPack Decoded-Result Disk Store (`dstorage/store.rs`, exact 48 B keys `#1549`) — Verdict: `NEW` (P2, M)
- **VODKA** (`vodka-main/crates/larp-hle/src/modules/dstorage/store.rs`, 1081 lines):
  - Persistent append-only `data.bin` + `index.bin` under `cache/dstorage/` (default 256 GiB cap via `LARP_DSTORAGE_CACHE_GB`), storing decoded BCPack textures.
  - Exact 48-byte keys (`path_hash`, `file_size`, `mtime`, `offset`, `src_size`, `intermediate_size`, `dst_size`, `options`) prevent hash-collision corruption (`#1549`).
  - Dual CRC-32 validation, async background writer (256 MiB queue cap), TLS scratch reuse, and `IDENTITY` format-version invalidation hash.
- **Trade-off for VIctory**: Because VIctory's L1-strip + SWAR (+ V4.2b AVX2 Phase 3) BCPack decoder is already very fast and 256 GiB of SSD wear/space is aggressive as a silent default, port `store.rs` as **P2** with a conservative default cap (e.g., opt-in or 16–32 GiB default via `VICTORY_DSTORAGE_CACHE_GB`, disabled by default on `< 64 GiB` free disk).

#### 4. Priority Classes (`#4014`), RAM-Capped Workers & HoL-Bypass Cap — Verdict: `VODKA-BETTER` (P1, S)
- **4 Priority Classes (`#4014`)**:
  - **VIctory BUG** (`crates/victory-hle/src/modules/dstorage.rs:878, 1541`): Only implements **3** priority classes (`priority.clamp(-1, 1)`), clamping `DSTORAGE_PRIORITY_REALTIME (2)` down to `High (1)`!
  - **VODKA** (`vodka-main/crates/larp-hle/src/modules/dstorage.rs:429, 578`): Implements all **4** Xbox/DirectStorage priority classes (`Low=-1, Normal=0, High=1, Realtime=2`) with `COST = [1000, 100, 10, 1]`.
- **RAM-Capped Worker Count & 6C/12T Streaming Cap**:
  - **VIctory** (`dstorage.rs:991`): Scales workers as `available_parallelism().min(16)` with **no RAM ceiling** and no low-core-count cap — on 16 GiB / 12-thread PCs, 12–16 decompression workers compete with the title's main/render threads and blow working-set RAM.
  - **VODKA** (`dstorage.rs:514–552`): Caps workers by physical RAM (`<=16G -> 4, <=24G -> 6, <=32G -> 12, <=64G -> 16, >64G -> 24`) AND caps to `2` on `<=12T` CPUs (unless the CPU has `>=4` E-cores).
- **HoL-Bypass Cap (`MAX_HOL_BYPASS = 4`)**:
  - **VIctory** (`dstorage.rs:373–384`): `staging_next()` (`VICTORY_DSTORAGE_STAGING_NEXT=1`) is **OFF by default**, and when enabled has no starvation guard against unbounded small-request bypasses.
  - **VODKA** (`dstorage.rs:395, 654–720`): Enables HoL bypass by default when a lane's head doesn't fit staging, capped at `MAX_HOL_BYPASS = 4` so a steady stream of tiny requests can never indefinitely starve a large high-priority asset.

#### 5. `IDStorageFile` Pinning (`#5461`) & Unrun Mip-Read Cleanup (`#2231`)
- **`#5461` (`EQUIVALENT`)**: VIctory (`dstorage.rs:1775–1797, 1486`) **already has `HeldFile`** calling `add_ref_instance` on enqueue and releasing on finish. Minor polish: drop `HeldFile` *before* acquiring `scheduler.lock()` (matching VODKA `dstorage.rs:636`) so `Release()`/`CloseHandle` never runs under the scheduler mutex.
- **`#2231` (`SKIP`)**: Unrun mip-read cleanup only applies to VODKA's transient `larp_gpu::mips::Destination::Buffer` mip-buffer architecture (Domain V1.9). VIctory writes `PAGE_DESTINATION` directly through `xmem` without transient GPU mip buffers.

#### 6. `xasync.rs` Lifetime Pinning (`#5490`) & `XTaskQueueTerminate`/`XAsyncGetStatus` Races (`#2217`, `#2287`) — Verdict: `COMPLEMENTARY` (P0, M)
Actual code inspection uncovered **3 critical concurrency bugs in VIctory `crates/victory-hle/src/modules/xasync.rs`**:
1. **Use-After-Free in `complete_call` & `complete` (`#5490`, VIctory `xasync.rs:778–811`)**:
   - `complete_call` calls `queue(handle)` **after** publishing the completion status — if another thread sees completion and calls `XTaskQueueCloseHandle`, `queue()` dereferences a freed handle!
   - `complete()` reads `(*block).callback` **after** publishing status — if a polling thread sees `XAsyncGetStatus() == S_OK` and frees/reuses the `XAsyncBlock`, `complete()` reads freed memory!
   - **VODKA fix** (`vodka-main/crates/larp-hle/src/modules/xasync.rs:658–740`): Pins an `Arc<Queue>` reference (`queue_ref`) on the `Call` at `XAsyncBegin` time AND snapshots `(callback, context)` *before* publishing `completed`!
2. **Deadlock + Lost Status Race + Double-Result Race (`#2287`, VIctory `xasync.rs:788–804, 880`)**:
   - `complete_call` holds `call.done` mutex across `release(block)` / `OP_CLEANUP` -> **re-entrant deadlock** if cleanup touches `XAsync*`.
   - `complete_call` removes the block from `CALLS` *before* `status.store()` -> a concurrent `XAsyncGetStatus(block, wait=true)` can miss `CALLS` and spuriously return `E_PENDING`!
   - `XAsyncGetResult` (`line 880`) lacks a `taking_result` atomic/locked guard against two threads concurrently fetching and double-freeing the result payload.
   - **VODKA fix** (`xasync.rs:700–830`): Sets `status` under lock, notifies condvar, drops lock before cleanup/callbacks, removes from `CALLS` only after completion & result handoff, and guards `XAsyncGetResult` with `taking_result` (keeping result intact on `E_NOT_SUFFICIENT_BUFFER` retry).
3. **`XTaskQueueTerminate` Incomplete Semantics (`#2217`, VIctory `xasync.rs:506–534`)**:
   - VIctory ignores `_wait: bool`, drains *other* queues' tasks when ports are shared via composite queues, never drains `POOL` tasks belonging to the queue, never waits for in-flight callbacks before firing `callback`/returning, and delayed timer threads sleep blindly without waking on termination.
   - **VODKA fix** (`xasync.rs:420–565`): Tracks per-queue `in_flight` + `Port::drain_owner(queue_id)` + `Condvar` wait when `wait == true`, wakes delayed-submit sleepers via condvar on terminate, and invokes the termination callback only after all in-flight callbacks for that queue drain.
- **VIctory Strengths to KEEP in `xasync.rs`**:
  - Safe `Monitors` registry with in-flight invocation tracking and blocking `unregister()` wait (`xasync.rs:193–310`).
  - `is_current(&call, block)` ABA guard in `XAsyncSchedule` (`xasync.rs:734`).
  - `zeroed(block)` abandoned-result recovery in `XAsyncBegin` (`xasync.rs:690–703`).

#### 7. `xmem.rs` Placeholder Coalescing (`#2392`) — Verdict: `VODKA-BETTER` (P1, M)
- **VIctory BUG** (`crates/victory-hle/src/modules/xmem.rs:1850–1863, 2386–2423`):
  - `map` -> `show()` maps multi-page runs (`run * PAGE`) by calling `split()` (`VirtualFree(MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER)`) **and NEVER calls `MEM_COALESCE_PLACEHOLDERS` or a page-by-page fallback**.
  - When previously mapped pages in a range were unmapped individually, the underlying VA range consists of separate 64 KiB placeholders. A subsequent multi-page `MapViewOfFile3` over that range fails with `ERROR_INVALID_ADDRESS`, returning `NULL` to the title!
- **VODKA Fix** (`vodka-main/crates/larp-hle/src/modules/xmem.rs:1074–1193`):
  - Tracks placeholder boundaries, calls `join()` (`VirtualFree(base, size, MEM_RELEASE | MEM_COALESCE_PLACEHOLDERS)`) before multi-page `MapViewOfFile3`, and falls back to page-by-page mapping if coalescing fails (e.g., partial range).
- **Win10 Compatibility**: `MEM_COALESCE_PLACEHOLDERS` (`0x0000_0001`) + `VirtualAlloc2` + `MapViewOfFile3` were introduced together in **Windows 10 1803 (RS4)** — the exact same baseline VIctory's `xmem.rs` already requires!
- **Keep VIctory's unique strengths**: `soft_views`, parallel `VICTORY_MAP_THREADS`, `commit_refused`, and `page_window`.

---

## V4.4 — HLE / Loader Stability & Conveniences

### Code-Level Comparison

#### 1. `console_insn.rs` (`CLZERO` Patching) — Verdict: `COMPLEMENTARY` (P1, M)
- **What VIctory ALREADY does** (`crates/victory-loader/src/console_insn.rs:94–137, 359–415, 779–789` + `console_insn_decode.rs`):
  - **Already patches `CLZERO` loops!** (`VICTORY_PATCH_CLZERO`, default ON) — lazily on the first `#UD` trap via atomic `cmpxchg16b` writing a 5-byte `jmp rel32` to `clzero_stub`.
  - **Broader instruction coverage than VODKA**: Also lazily patches `CLWB` -> multi-byte NOP, `MONITORX`/`MWAITX` -> NOP/`pause`, optional `SSE4a` -> SSE2 stub, AND handles `zero_through_fault` for write-watch guarded pages!
  - VIctory's `clzero_stub` handles unaligned `rax` natively (`and rcx, -64`) without faulting back to VEH.
- **Where VODKA is better** (`vodka-main/crates/larp-loader/src/console_insn.rs:878–1194`, `windows.rs:88`, `#4648`):
  - **Load-time scanning & patching** (`patch_clzero_loops` called during `windows::load` *before any title thread starts*): eliminates ALL runtime `#UD` traps and ALL live-code-patching races on SMP systems!
  - Checks `CPUID 0x8000_0008 EBX[0]` (`host_has_clzero()`) so Zen 1+ AMD hosts skip patching and run hardware `CLZERO` natively.
  - Uses `iced-x86` (already in VIctory's root `Cargo.toml:48`!) to match broader loop shapes (`cmp` variants + `jb rel32`, not just 12-byte `jb rel8`).
  - Emits 14 tiny shared leaf thunks (one per limit register `r1..r15 != rsp`, 4 KiB total) patched via `call rel32` + multi-byte NOPs:
    - Aligned fast path (`test al, 0x3f; jz`): 8× `mov qword [rax + 8*k], 0` directly with **zero `push/pop` stack traffic and zero `and` mask**.
- **Best Synthesis Recipe**:
  - Add a load-time pass in `crates/victory-loader/src/windows.rs` (when `!host_has_clzero()`) using `iced-x86` to pre-patch `CLZERO` loops before `spawn_main`, using VODKA's 14 zero-stack aligned leaf thunks — with the unaligned cold branch executing `mov rcx, rax; and rcx, -64` natively (avoiding VEH round-trips!) instead of trapping back to `clzero`.
  - Keep VIctory's lazy VEH fallback, `zero_through_fault`, and lazy `CLWB`/`MONITORX`/`MWAITX`/`SSE4a` patching.

#### 2. `LARP_GAME_LANGUAGE` (13 In-Game Languages) — Verdict: `NEW` (P2, S)
- **VIctory**:
  - `crates/victory-hle/src/modules/xpackage.rs:293`: Slot `0x58` (`XPackageGetUserLocale`) is `missing::<11>`!
  - `crates/victory-hle/src/modules/kernel.rs`: Does **not** intercept `GetUserDefaultLocaleName` (and does not list `"api-ms-win-core-localization-*"` in `kernel::module().dlls`).
- **VODKA**:
  - `vodka-main/crates/larp-hle/src/modules/kernel.rs:478–541`: Implements `parse_game_language` (validates BCP-47 tag, ignores empty/`"auto"`/`"default"`/`"system"`, normalizes `_` -> `-`) and intercepts `GetUserDefaultLocaleName` across `kernel32.dll`, `kernelbase.dll`, and `api-ms-win-core-localization-*` (forwards to host `kernelbase.dll!GetUserDefaultLocaleName` when unset; sets `ERROR_INSUFFICIENT_BUFFER` if caller buffer is too small).
  - `vodka-main/crates/larp-hle/src/modules/xpackage.rs:273–286`: Implements slot `0x58` (`user_locale`), returning the override or querying host `GetUserDefaultLocaleName`.
  - 13 supported game locales (`vodka-main/launcher/src-tauri/src/config.rs:151–154`): `en-US`, `fr-FR`, `de-DE`, `it-IT`, `es-ES`, `es-MX`, `pt-BR`, `pt-PT`, `ru-RU`, `pl-PL`, `ko-KR`, `zh-CN`, `zh-TW` (plus `"auto"`).
- **Recipe**: Add `VICTORY_GAME_LANGUAGE` in `kernel.rs` (add `"api-ms-win-core-localization-*"` to `dlls` and export `GetUserDefaultLocaleName`) and wire slot `0x58` in `xpackage.rs` — **preserving VIctory's `unregister_progress` at slot `0x50`** (`xpackage.rs:292`, which VODKA leaves as `missing::<10>`). Fully Win10-compatible.

#### 3. Display-Sleep Guard (`SetThreadExecutionState`), Headless Window Exit Guard (`#96`) & Console-Close Cache Save
- **Display-sleep guard (`SetThreadExecutionState`) — Verdict: `EQUIVALENT` (tiny pre-window polish)**:
  - **VIctory ALREADY HAS IT** in `crates/victory-hle/src/modules/lifecycle.rs:328, 344–354`: `keep_awake()` calls `SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED)` on the title's window thread inside `hook(hwnd)`, with `VICTORY_KEEP_AWAKE=0` opt-out!
  - **VODKA** (`vodka-main/apps/larp/src/run.rs:124–149`): Uses an RAII `SleepInhibitGuard` on the CLI thread in `run()`, covering pre-window startup and resetting `ES_CONTINUOUS` on Drop.
  - **Minor polish**: Optionally invoke `keep_awake()` (with RAII reset on Drop) in `apps/victory/src/run.rs` before `spawn_main` so long initial shader compiles before `CreateWindowExW` also inhibit display sleep.
- **Headless Window Exit Guard (`#96`) — Verdict: `NEW` (P1, S)**:
  - **VODKA** (`vodka-main/crates/larp-gpu/src/host.rs:14690–14699`): On every `present()`, checks `IsWindow(Some(p.hwnd))`; if the window was destroyed externally (Task Manager "End Task", forced `WM_CLOSE`, session/screensaver teardown), logs an error and exits instead of spinning forever as a headless zombie process.
  - **VIctory** (`crates/victory-gpu/src/host.rs:15322, 15816–15865`): Stores `p.hwnd` in `Presenter` (`line 15322`) and hooks `WM_SYSCOMMAND/SC_CLOSE` in `lifecycle.rs:602`, **but NEVER checks `IsWindow(p.hwnd)` during `present()`**.
  - **Better VIctory Recipe**: Add the `!IsWindow(p.hwnd)` check in `crates/victory-gpu/src/host.rs` `present()`, and instead of bare `std::process::exit(1)` (which leaks DualSense adaptive trigger state and drops unsaved pipeline caches!), trigger clean shutdown (release pads + `save_pipeline_cache()` + `TerminateProcess`/`exit(1)`).
- **Bonus — Console-Close Pipeline Cache Save (`NEW`, P2, S)**:
  - **VODKA** (`vodka-main/crates/larp-hle/src/modules/kernel.rs:246–262`) registers a `SetConsoleCtrlHandler` calling `save_pipeline_cache()` on `CTRL_C`/`CTRL_BREAK`/`CTRL_CLOSE`.
  - **VIctory** (`crates/victory-hle/src/modules/gameinput.rs:242–264`) already registers a `SetConsoleCtrlHandler` calling `gameinput::shutdown()`, but does **not** save the GPU pipeline cache there (only `lifecycle.rs:775` saves it on window `SC_CLOSE`). Adding `victory_gpu::pipeline::save_pipeline_cache()` to that console-ctrl handler takes 2 lines and prevents losing newly compiled shaders on Ctrl+C / terminal close.

#### 4. Dual-CCD L3 Domain Pinning (`placement.rs` vs `cpus.rs` / `kernel.rs` / `cores.rs`) — Verdict: `COMPLEMENTARY` (P1, M)
- **What VIctory currently has**:
  - `crates/victory-hle/src/modules/cpus.rs`: Intercepts `GetLogicalProcessorInformation` (`VICTORY_REPORT_CORES`) to report/cap logical processor count.
  - `crates/victory-hle/src/modules/kernel.rs:450–663`: Intercepts `SetThreadGroupAffinity` (`VICTORY_TITLE_AFFINITY=fast|free|keep`, `VICTORY_TITLE_SLOW_SPREAD=1`), remapping console processor indices onto P-cores first via `GetSystemCpuSetInformation` efficiency classes. **GAP:** `GetSystemCpuSetInformation` only reports efficiency class, **NOT L3 cache size!** On **Ryzen 7950X3D / 9950X3D** (96 MiB 3D V-Cache CCD0 vs 32 MiB CCD1) or **Ryzen 7950X / 9950X** (symmetric dual-CCD 32+32 MiB), all cores share one efficiency class, so VIctory does NOT confine title threads to the V-Cache CCD or a single CCD (incurring cross-CCD Infinity Fabric latency!).
  - `crates/victory-gpu/src/cores.rs:101–266`: Has `VICTORY_SUBMIT_CORE=1` (CCD0 last core for `victory-submit`), `VICTORY_FAST_CORES` (default 2, CPU sets for GPU threads), and opt-in `VICTORY_OWN_CPUS=auto` (puts GPU background workers on CCD1).
- **What VODKA does better** (`vodka-main/crates/larp-hle/src/modules/placement.rs:175–375, 582–640`):
  - Queries `GetLogicalProcessorInformationEx` with `RelationProcessorCore` + **`RelationCache` (Level 3)** (100% Win10-compatible!).
  - `largest_cache_mask(&caches, fast)` automatically selects:
    1. The larger L3 cache domain on asymmetric X3D CPUs (96 MiB V-Cache CCD), OR
    2. CCD0 on symmetric dual-CCD CPUs when a single CCD has `>= 14` (`CONSOLE_PROCESSORS`) logical processors (e.g., 9950X 8C/16T per CCD).
  - Confines title main thread + all title-created threads (via `CreateThread` interception + `SetThreadAffinityMask` / `SetThreadGroupAffinity` remapping) to that single L3 domain, while routing background DirectStorage & pipeline-compile workers to E-cores / the secondary CCD (`BACKGROUND_MASK`, `LARP_BG_ECORES`).
- **Best Synthesis Recipe**:
  - Upgrade `crates/victory-hle/src/modules/kernel.rs` (or extract a shared topology helper with `victory-gpu/src/cores.rs`) to query `GetLogicalProcessorInformationEx(RelationCache)` alongside P-core efficiency class:
    - Order processors: `[largest-L3 / primary-CCD P-cores] -> [other P-cores] -> [E-cores]`.
    - Pin title threads onto the primary L3 CCD when asymmetric (X3D) or `>= 14` logical threads fit on one CCD (default ON, overrideable via `VICTORY_TITLE_AFFINITY`).
    - Intercept `CreateThread` (combining affinity binding + V4.1b `console_float_mode()`!) and `SetThreadAffinityMask`.
    - Keep `VICTORY_SUBMIT_CORE=1` and `cpus.rs` (`VICTORY_REPORT_CORES`).

#### 5. `xgamesave.rs` Save-Slot Recovery & Identity Checks (`d522834`, `4a13f4b`) — Verdict: `COMPLEMENTARY` (P0, S)
Line-by-line inspection revealed that VODKA originally ported VIctory's `#870` recovery rule (see VODKA `xgamesave.rs:189` comment: `/// VIctory's recovery rule`) and then added **4 critical data-loss hardening fixes that VIctory does NOT have yet**:

| Hardening Check | VODKA (`vodka-main/.../xgamesave.rs`) | VIctory (`crates/victory-hle/.../xgamesave.rs`) | Data-Loss Risk in VIctory |
| :--- | :--- | :--- | :--- |
| **1. Container identity check inside `current(dir)`** | `lines 216–219`: verifies `dir.file_name()` matches `container_dir("", &name)` (case-insensitive) **before** accepting a version & pruning older ones | **MISSING** (`lines 228–235`): `current()` never checks `name` vs `dir`! | **HIGH:** A corrupt/stray `v4` with wrong container name in `test~<hash>` causes VIctory to **delete `v1`**, then `current_named()` rejects `v4`, permanently wiping the save! |
| **2. Blob-completeness check before accepting/pruning** | `lines 220–227`: verifies every blob file `0..blobs.len()` exists and `m.is_file()` before accepting version or pruning older versions | **MISSING** (`lines 191–203, 230`): `load()` only reads `manifest`! | **HIGH:** A newer `v3` with valid manifest but missing/quarantined blob `0` causes VIctory to **delete `v1`**, then fail every `read()` with `NO_ACCESS`! |
| **3. Safe `.new` cleanup, non-fatal prune & `read_dir` error handling** | `lines 194–204, 228–230`: only deletes canonical `v<N>.new`, ignores prune errors (`let _ = remove_dir_all`), propagates `entry?` / `file_type()?` | `lines 212–235`: deletes *any* `*.new`, fails `current()` if deleting `.new` or `v{old}` fails (e.g. AV/Explorer lock!), silently `.flatten()`s `read_dir` errors | **MEDIUM:** Transient file lock on stale `v1` blocks reading good `v2`; unrelated `*.new` dirs deleted. |
| **4. Checked version bump & `highest == 0` check** | `lines 233–235, 488`: returns `Err(InvalidData)` if stray `v<N>` file exists with no valid dir; `v.highest.checked_add(1)` | `lines 225, 511`: returns `Ok(None)` if only non-dir `v1` exists; unchecked `v.highest + 1` | **LOW:** Edge-case corruption / overflow handling. |

- **VIctory Strengths to KEEP in `xgamesave.rs`**:
  - `commit()` fallback when `hard_link` fails (`line 297`): VIctory calls `write(path, &std::fs::read(from)?)` which invokes **`sync_all()`**! VODKA (`line 278`) uses `std::fs::copy()` which does NOT flush to disk.
  - VIctory's 500-line multi-process crash-point test suite (`lines 976–1492`, `step()`, `crash_child`).
- **Recipe**: Add VODKA's 4 hardening checks into VIctory's `current()` & `Update::submit()` AND port VODKA's unit test `a_bad_newer_version_does_not_displace_the_last_complete_save` (`vodka-main/.../xgamesave.rs:502–522`) alongside VIctory's existing crash tests.

#### 6. `PROCESS_POWER_THROTTLING_EXECUTION_SPEED` (EcoQoS Opt-Out) in `runtime.rs` — Verdict: `OURS-BETTER` (SKIP)
- **VIctory** (`crates/victory-hle/src/runtime.rs:233–302, 344–351`) **ALREADY implements everything VODKA has and more**:
  - Applies `PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION` and `PROCESS_POWER_THROTTLING_EXECUTION_SPEED` in **separate** `SetProcessInformation` calls so Windows 10 builds lacking the Win11 EcoQoS bit never fail the timer-resolution call.
  - Supports `VICTORY_EFFICIENCY_MODE=1` opt-in, `ABOVE_NORMAL_PRIORITY_CLASS` (`VICTORY_PROCESS_PRIORITY`), and includes a dedicated Win10+ unit test.
- **Action**: Nothing to port.

---

## Recommended Implementation Order (by Impact & Risk)

1. **P0 — Stability & Audio Crackling Cure (Zero Cache Impact)**
   - **V4.4e**: `xgamesave.rs` identity + blob-completeness checks (tiny `S` patch, prevents permanent save loss).
   - **V4.3f**: `xasync.rs` `#5490`/`#2217`/`#2287` UAF, deadlock & termination races.
   - **V4.1b**: MXCSR FTZ+DAZ (`0x8040`) across title & audio threads (`S`, immediate CPU/audio spike relief).
   - **V4.1a + V4.2a**: XMA `audio.rs` 2-worker MMCSS/TIME_CRITICAL + split locks + 60 ms lead + 50 ms hold + `#1127` bounds + `xma.rs` O(1) VLC / `quant_table()` / `PacketCursor` (keeping `VICTORY_AUDIO_LOCK` & `end` bit clamp).
   - **V4.1d**: `apu.rs` async Opus workers + pooled `OpusDecoder` + TLS scratch + `owed: AtomicU32`.
2. **P1 — Throughput, Stutter & Ergonomics**
   - **V4.3g**: `xmem.rs` `MEM_COALESCE_PLACEHOLDERS` + page-by-page fallback (`#2392`).
   - **V4.3d + V4.3b**: `dstorage.rs` 4 priority classes (`#4014`), RAM-capped workers, `MAX_HOL_BYPASS = 4`, and `inflate_cache.rs`.
   - **V4.1e + V4.1c**: Async DSP convolution + unrolled FFT (`dsp.rs`/`convolve.rs`) and `SetThreadPriority` `<=12T` cap + `SetProcessPriorityBoost`.
   - **V4.4d**: Dual-CCD L3 domain pinning (`RelationCache`) + `CreateThread` / `SetThreadAffinityMask`.
   - **V4.2b**: Merge VODKA's 2×8-wide AVX2 Phase 3 rANS loop into VIctory's `bcpack.rs`.
   - **V4.4a**: Load-time `CLZERO` loop patching (`CPUID` check + `iced-x86` + 14 zero-stack thunks).
   - **V4.4c**: `IsWindow(p.hwnd)` headless exit guard (with clean pad + pipeline cache shutdown).
3. **P2 — Polish & Optional Disk Cache**
   - **V4.4b**: `VICTORY_GAME_LANGUAGE` (`GetUserDefaultLocaleName` + `XPackageGetUserLocale` slot `0x58`).
   - **V4.4c (bonus)**: Save pipeline cache inside `SetConsoleCtrlHandler`.
   - **V4.3c**: Optional persistent BCPack `dstorage/store.rs` (conservative default cap).
4. **Skip / Already Superior**
   - **V4.2c** (`larp-deflate` / `larp-opus` C vendoring — violates `xtask/src/policy.rs`; keep `zlib-rs` & `opus-pure`), **V4.3a** (`ReOpenFile` — VIctory already better), **V4.3e** (`#2231` — coupled to V1.9), **V4.4f** (EcoQoS — VIctory already better).

