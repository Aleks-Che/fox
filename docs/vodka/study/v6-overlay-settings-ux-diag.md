# Domain V6 Audit: F9 Overlay, Live World/FPS Sliders, F10 Menu, Stall/Crash Diagnostics & Win32 Launcher UX

- **Baseline:** VIctory (`windows10` branch) vs **VODKA v0.6.3** (`vodka-main/`, GPL-3.0-or-later)
- **Scope:** V6.1 (F9 Performance Overlay & Pipeline Banner), V6.2 (Live World & Performance Sliders), V6.3 (In-Game F10 Settings Menu), V6.4 (Hang/Stall Watchdog, Hitch Logger & Crash Classifier), V6.5 (Native Win32 Launcher UX Upgrades & Explicit Skip List)
- **Target Save Path:** `docs/vodka/study/v6-overlay-settings-ux-diag.md`

---

## Executive Summary

| Item ID | Feature | Verdict | Priority | Effort | Cache Impact | Target Files in VIctory |
|---|---|---|---|---|---|---|
| **V6.1a** | **F9 Performance Overlay** (Off → Simple → Full, off-present worker, O(N) 1%/0.1% lows, frametime graph, `NtQuerySystemInformation` busiest thread, HDR10 PQ encoding, FG present hook) | **VODKA-BETTER** | **P1** | **M** | **0%** (CPU raster + `CopyTextureRegion`, no shaders/PSO) | `crates/victory-gpu/src/overlay.rs`, `crates/victory-gpu/src/overlay/{font.rs, perf.rs}`, `crates/victory-gpu/src/hdr.rs`, `crates/victory-gpu/src/host.rs`, `crates/victory-gpu/src/streamline.rs`, `crates/victory-hle/src/modules/gameinput.rs` |
| **V6.1b** | **Pipeline Compilation Top Banner** (`VICTORY_PIPELINE_BANNER=on\|startup\|off`, `VICTORY_HIDE_PIPELINE_BANNER`) | **NEW** | **P1** | **S** | **0%** | `crates/victory-gpu/src/pipeline/make.rs`, `crates/victory-gpu/src/overlay.rs` |
| **V6.2a** | **`SettingsManager` Hook + Live Draw Distance (`VICTORY_DRAW_SCALE`), Title Motion Blur, & Live FPS-Cap Commit Fix (`20/30/40/60`, `apply_live_fps`)** | **VODKA-BETTER** | **P1** | **M** | **0%** (title `0x6F8` settings block, not shaders) | `crates/victory-game/src/settings.rs` (new), `crates/victory-hle/src/settings.rs` (lean), `crates/victory-hle/src/live.rs`, `crates/victory-gpu/src/frame.rs`, `crates/victory-loader/src/frame_rate.rs`, `apps/victory/src/run.rs` |
| **V6.2b** | **Live Crowd & Traffic Density Sliders** (`VICTORY_CROWD_DENSITY`, `VICTORY_TRAFFIC_DENSITY`, 5 naked `vmulss` detours) | **NEW** | **P1** | **S** | **0%** | `crates/victory-hle/src/population.rs` (new), `crates/victory-hle/src/live.rs`, `apps/victory/src/run.rs` |
| **V6.2c** | **Rain Collision Height-Range Sync Fix** (`rainrange.rs` — fixes 1-frame ground-fog jumps in rain) | **NEW** | **P1** | **S** | **0%** | `crates/victory-hle/src/rainrange.rs` (new), `apps/victory/src/run.rs` |
| **V6.2d** | **`LARP_LIGHT_REFRESH` (`watch.rs` lock-free `PUBLISHED` bitmap fast path — *not* a lighting tweak)** | **NEW** *(Domain V1.7)* | **P2** *(track in V1)* | **M** | **0%** | `crates/victory-gpu/src/watch.rs` *(cross-reference Domain V1.7)* |
| **V6.3** | **Full In-Game `F10` Settings Menu** (3-tab Picture/Untested/Controls + `settings.ini` + live rebinding) | **COMPLEMENTARY** *(Defer)* | **P3** | **XL** | **0%** | Defer full port; prefer lean `live.toml` + Win32 launcher + hotkeys (optional minimal F10 Quick-Live HUD later: Effort **M**, **P2**) |
| **V6.4a** | **20s Hang/Stall Watchdog + Lock-Wait Slot Tracker** (`stall.rs`, `VICTORY_STALL_S=20`, `stalls.log`, pre-30s stack dump) | **NEW** | **P1** | **S** | **0%** | `crates/victory-gpu/src/stall.rs` (new), `crates/victory-gpu/src/{host.rs, frame.rs, watch.rs}`, `crates/victory-loader/src/stacks.rs` (un-gate `dump_stacks`), `apps/victory/src/run.rs` |
| **V6.4b** | **Per-Frame Hitch Logger** (`VICTORY_HITCH_MS=65`, 10 atomic µs breakdown slots) | **NEW** | **P1** | **S** | **0%** | `crates/victory-gpu/src/{host.rs, frame.rs, pipeline/make.rs}` |
| **V6.4c** | **Post-Exit Crash Classifier** (`diagnose_run`, `diagnose_cpp_exception`, `fault_site`, PID/timestamp-scoped `crashes.log` reader) | **NEW** | **P0** | **S** | **0%** | `apps/victory-launcher/src/crash_diag.rs` (new), `apps/victory-launcher/src/{runner.rs, ui.rs}` |
| **V6.4d** | **Baseline Diagnostics (`stacks.rs`, `aftermath.rs`, `tdr.rs`, `crash.rs`)** | **OURS-BETTER / EQUIVALENT** | — | — | **0%** | Keep ours (`stacks.rs` is safer; `tdr.rs` is VIctory-only; `aftermath.rs` equivalent). Optionally port 15-line `0x80000003` TLS `+0x180..+0x1D0` dump to `crates/victory-loader/src/crash.rs`. **Bonus bugfix (P0):** fix `>> 20` unit bug in `apps/victory/src/nvprofile.rs:456`. |
| **V6.5a** | **Win32 Pre-Launch PC Checks** (multi-drive Pagefile check via `RegGetValueW` + `GetDiskFreeSpaceExW`, HAGS bugfix `#269`, auto `nv-profile --check` prompt on Play, game-files/remapper/overlay check) | **VODKA-BETTER** | **P0** | **S** | **0%** | `apps/victory-launcher/src/pc_check.rs` (new), `apps/victory-launcher/src/{config.rs, runner.rs, ui.rs}`, `apps/victory/src/{main.rs, nvprofile.rs}` |
| **V6.5b** | **Atomic Save Import Helper** (`save_import.rs` — 2-rename atomic swap, timestamped backup, rollback, junction safety, `SARC*` slot validator) | **NEW** | **P2** | **S** | **0%** | `apps/victory-launcher/src/save_import.rs` (new), `apps/victory-launcher/src/ui.rs` (Tab 6 button) |
| **V6.5c** | **Skip List:** Tauri/WebView2 Launcher, `MFG-Unlocker` (`LARP_MFG_UNLOCKER`), unconditional `.asi`/ViceHook exe-adjacent mod injection | **SKIP** | — | — | — | Do not port (retain native 8-tab Win32 Rust launcher & opt-in `%LOCALAPPDATA%\victory\mods` `.dll`-only loader) |

---

## V6.1 — F9 Performance Overlay & Pipeline Compilation Banner

### 1. Code-Level Comparison

#### What VIctory Currently Has (`crates/victory-gpu/src/host/panel.rs`, `compose.rs`, `cardmeter.rs`, `host.rs`)
- **`crates/victory-gpu/src/host/panel.rs` (484 lines)** is gated behind `#[cfg(feature = "diagnostics")]` (`crates/victory-gpu/src/host.rs:7008-7009, 16055-16056, 16145-16146`), which is **off by default** in `crates/victory-gpu/Cargo.toml:33`. Release users get **no overlay at all**.
- When built with `--features diagnostics`, `host/panel.rs` draws a monochrome white-on-black 40×9 character box toggled via `F3` (`VICTORY_PANEL=1`), using a 5×7 uppercase-only bitmap (`panel.rs:64-108`) copied onto the swapchain backbuffer via `CopyTextureRegion` (`panel.rs:430`).
- **Four concrete limitations in VIctory's `host/panel.rs`:**
  1. **HDR10 blinding bug (`panel.rs:139`):** For `DXGI_FORMAT_R10G10B10A2_UNORM`, `colours()` writes raw `[0xFF; 4]` (1023/1023/1023 = **10,000 nits peak PQ white** when `VICTORY_HDR=1` is active!). `crates/victory-gpu/src/hdr.rs` has no `pq_encode()` / `pq_word()` helper (PQ conversion currently lives only inside `compose.rs:38-55` HLSL).
  2. **Synchronous on Present thread (`panel.rs:347, 379`):** Rasterizes and copies `painted()` directly inside `Host::present`, and allocates 4 upload buffers + 1 DEFAULT-heap GPU buffer (`panel.rs:247-273`), leaking old buffers via `std::mem::forget` on resize (`panel.rs:372`).
  3. **Missing Frame Generation & player metrics:** Only renders on `Host::present` (skipped if DLSS-G presents via its own queue/buffers); lacks FG presented FPS, 1% / 0.1% lows, frametime bar graph, CPU % / busiest thread, and pipeline compilation progress.
  4. **No Pipeline Compilation Banner:** `crates/victory-gpu/src/pipeline/make.rs` exposes `library::MADE`, `library::LOADED`, `pipeline::making()`, and `pipeline::hold_present()` (`VICTORY_FIRST_HOLD`), but displays **zero visual feedback** while pipelines compile on startup or in-world.
- Meanwhile, **`crates/victory-gpu/src/cardmeter.rs` (425 lines)** is a backend D3D12 timestamp profiler (`Sync`/`Check`/`Lists`/`Pipeline`, logging per-list/per-pipeline GPU ms every 256 frames — orthogonal and complementary to an in-game HUD). **`crates/victory-gpu/src/compose.rs` (599 lines)** handles two-plane scene+UI compositing, letterboxing, linear-light exposure (`VICTORY_EXPOSURE`), and HDR10 BT.709→BT.2020/PQ UI compositing.

#### How VODKA's F9 Overlay & Pipeline Banner Work
- **Compositor architecture (`vodka-main/crates/larp-gpu/src/overlay.rs`, 957 lines):**
  - **Zero external dependencies, zero D3D12 shaders/PSO/descriptor heaps, 0% pipeline cache impact.**
  - Three independent slots (`Place::Middle` = F10 menu, `Place::Corner` = F9 perf HUD, `Place::Top` = pipeline compilation banner; `overlay.rs:95-116`). When no slot is active, `Host::present` reads a single `SHOWN.load(Acquire)` atomic (`overlay.rs:172-174`).
  - CPU-rasterizes panels (`raster()`, `overlay.rs:496-642`) with DPI-aware fractional coverage anti-aliasing (`corner_scale()` quantized to 1/8ths via `shown_dpi()`, `overlay.rs:785-790`), 6 color themes (`Ember`, `Obsidian`, `Paper`, `Zinc`, `Chalk`, `Ink` + `LARP_OVERLAY_THEME` token overrides, `overlay.rs:222-414`), and 6 band primitives (`Plain`, `Title`, `Selected`, `Rule`, `Head` 2× headline, `Bars` frametime histogram, `Meter` stacked progress/VRAM bar).
  - **HDR10-correct encoding (`overlay.rs:681-726`, `vodka-main/crates/larp-gpu/src/hdr.rs:78-109`):** For `DXGI_FORMAT_R10G10B10A2_UNORM` when `hdr::hdr_active()` is true, converts sRGB BT.709 → linear BT.2020 → ST 2084 PQ scaled to `hdr::paper_white()` nits via `hdr::pq_word()`, cached in a per-raster `HashMap<[u8; 3], u32>` so each unique color computes `powf` only once. Also encodes `Rgba8`, `Bgra8`, and linear `Rgba16f`.
  - **Upload & Present:** Copies straight from an `UPLOAD`-heap buffer (`host.upload_buffer(...)`, 256B pitch-aligned) into the swapchain backbuffer in `D3D12_RESOURCE_STATE_COPY_DEST` via `ID3D12GraphicsCommandList::CopyTextureRegion` (`overlay.rs:901-937`). Returned `ID3D12Resource` upload buffers are retained until the command list completes — zero leaks on resize.
  - **Works on BOTH normal and Frame Generation presents:** `overlay::record()` is invoked in `host.rs:14863` AND in `dlssfg.rs:1125` (`presented()` / `presented_more(extra)` at `host.rs:15139` / `dlssfg.rs:1927`).
- **Performance Collector & Off-Present Worker (`vodka-main/crates/larp-gpu/src/overlay/perf.rs`, 928 lines):**
  - `F9` (`VK_F9 = 0x78` in `gameinput.rs:386-390`) cycles `Off → Simple → Full → Off` (`LARP_PERF_OVERLAY=0|mini|simple|1|full`). Switching `Simple → Full` preserves collected 60s frame history (`switch_session()`, `perf.rs:389-393`).
  - **Off-present worker thread (`larp-perf-overlay`, `perf.rs:441-531`):** `perf::frame()` runs on Present, pushes frame delta into 120-frame graph deque + 60-second deque (`LOWS_OVER_MS = 60_000.0`), and every `250 ms` copies sampler buffers into a recycled `spare` buffer and wakes the worker via `Condvar`. Rasterization, OS memory/CPU queries, and D3D12 upload buffer allocation all happen **off the Present thread**; Present only calls `perf::drawn()` to clone the already-encoded `Prepared` upload buffer (`perf.rs:453-468`, `overlay.rs:876-879`).
  - **O(N) 1% / 0.1% Lows (`frame_lows()`, `perf.rs:302-319`):** Uses `select_nth_unstable_by(one - 1, descending)` to partition the slowest 1% of the 60s window in linear time, sorting only the tiny 1% tail for 1% mean, 0.1% mean, and longest frame.
  - **Low-overhead CPU & Busiest-Thread Sampling (`perf.rs:113-295`):** Calls `NtQuerySystemInformation(SystemProcessInformation = 5)` into a persistent static buffer (avoiding `CreateToolhelp32Snapshot` kernel section map/unmap and ~100 `OpenThread` syscalls/sec!) paired with `GetProcessTimes` / `GetSystemTimes` once per second. Highlights `busiest thread >= 90%` (CPU single-thread bottleneck indicator).
  - **Simple Mode:** Headline FPS (+ green `(FG)` presented rate when FG active) + frametime ms, optional upscaler `Render WxH > OutWxH` row, and `1% low`.
  - **Full Mode:** Adds 120-bar frametime graph (bars `> 1.5× median` highlighted as hitches), `1% low`, `0.1% low`, `longest`, `GPU % + MB/frame`, `CPU own% / PC%`, `busiest thread %`, `RAM GB`, `VRAM used / target / DXGI budget` + stacked per-pool VRAM meters (`hostmem`), `shared VRAM`, and `pipelines` + `compiling X now, Y queued`.
- **Pipeline Compilation Banner (`vodka-main/crates/larp-gpu/src/pipeline/make.rs:1450-1548`):**
  - Background thread `larp-pipelines-progress` wakes every `250 ms` and publishes a 40-column `Place::Top` panel (`"Compiling pipelines"` + `made / of` + accent progress `Band::Meter`).
  - Shown automatically during startup hold (`HOLD`) or any post-startup batch `>= 10` (`SHOWN_FROM = 10`), preventing 1–2 pipeline flashes during gameplay.
  - Controlled via `LARP_HIDE_PIPELINE_BANNER=1` or `LARP_PIPELINE_BANNER=off|0|startup` (`startup` shows only during startup hold, hides in-world).

### 2. Policy (`xtask/src/policy.rs`) & Windows 10 Verification

- **`xtask/src/policy.rs` check on `overlay/font.rs` (`vodka-main/crates/larp-gpu/src/overlay/font.rs`, 175 lines, ~6.1 KB):**
  - **PASSES cleanly with huge margin!**
  - Glyphs for ASCII `0x20..=0x7E` (5×9 → Scale2x 10×18) are encoded as human-readable `.` and `#` ASCII strings split by `/` (e.g. `".###./#...#/..."`).
  - `policy.rs:190-193` defines `is_payload = alphanumeric | '+' | '/' | '='`. Because `.` and `#` break every run, the longest payload run inside `GLYPHS` is `1` (far below `MAX_ENCODED_RUN = 512`).
  - `policy.rs:199-225` (`longest_hex_literal_run`): `font.rs` has only `[0x1F, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1F, 0, 0]` = **14 hex digits** (vs `512` limit).
  - File sizes (`font.rs` 6 KB, `overlay.rs` 35 KB, `perf.rs` 35 KB) are well under `MAX_FILE_SIZE = 1 MiB`; extension `.rs` is allowlisted.
- **Windows 10 Compatibility:**
  - `NtQuerySystemInformation(SystemProcessInformation = 5)` x64 `SYSTEM_PROCESS_INFORMATION` (`HEADER = 0x100`, `UniqueProcessId` at `+0x50`, `SYSTEM_THREAD_INFORMATION` stride `0x50`, `ClientId.UniqueThread` at `+0x30`) is ABI-stable across Windows 10 (1507–22H2) and Windows 11.
  - `GetDpiForWindow` is available on Windows 10 1607+; fall back gracefully to `96` DPI if absent.
  - `CopyTextureRegion` from `UPLOAD` buffer to swapchain backbuffer in `COPY_DEST` is standard D3D12 Feature Level 11.0+ on Win10.

### 3. Concrete Implementation Recipe (VIctory)
1. **Add `pq_encode()` & `pq_word()`** to `crates/victory-gpu/src/hdr.rs` (copying the 25-line ST 2084 + BT.709→BT.2020 math + unit tests from `vodka-main/crates/larp-gpu/src/hdr.rs:78-109`).
2. **Port `overlay/{mod, font, perf}.rs`** into `crates/victory-gpu/src/` (compiled unconditionally, NOT gated behind `diagnostics`!).
   - Map VIctory's existing data sources with zero V1 dependencies:
     - Upload buffer: `host.upload_buffer(pitch * height)` (`crates/victory-gpu/src/host.rs:15154`).
     - RAM: `crate::copystat::process_memory().1` (`crates/victory-gpu/src/copystat.rs:505` — move/expose outside `diagnostics` if needed).
     - VRAM: `host.video_memory()` (`[budget, used, shared_budget, shared_used]`, `crates/victory-gpu/src/host.rs:73`). Omit per-pool `hostmem` bars in Phase A (or hook them once V1 `hostmem` lands).
     - GPU busy % / copy MB: feed `overlay::perf::second(...)` from VIctory's existing frame-rate meter (`CARD_CLOCK_US` / `PREPARING[3]` in `host.rs`).
     - Pipeline counts: expose `pub(crate) fn host_counts() -> [u64; 4]` in `crates/victory-gpu/src/pipeline.rs` reading `library::MADE`, `library::LOADED`, `making()`, and queued count from `pipeline/make.rs`.
   - Call `overlay::record()` in `Host::present` right before transitioning `back` to `PRESENT` (`crates/victory-gpu/src/host.rs:16056`, keeping `host/panel.rs` behind `diagnostics` for deep developer counters if desired) AND wire `overlay::perf::frame()` / `presented()` + FG present hook in `crates/victory-gpu/src/streamline.rs` (for DLSS-G / FSR 3 FG).
3. **Wire `F9` hotkey** in `crates/victory-hle/src/modules/gameinput.rs` (same edge-triggered check as `F7`, calling `victory_gpu::overlay::perf::toggle()`), plus env vars `VICTORY_PERF_OVERLAY=off|simple|full`, `VICTORY_OVERLAY_THEME`, `VICTORY_PIPELINE_BANNER=on|startup|off`, `VICTORY_HIDE_PIPELINE_BANNER`.
4. **Add Pipeline Compilation Banner thread** in `crates/victory-gpu/src/pipeline/make.rs` publishing to `overlay::show_at_top()` / `hide_top()` using `SHOWN_FROM = 10` and `hold_present()`.
5. **Add GUI controls** on Launcher Tab 7 (`DualSense / HUD`): Overlay startup mode combo (`Выкл` / `Компактный` / `Полный`) and Pipeline Banner combo (`Всегда` / `Только старт` / `Скрыть`).

---

## V6.2 — Live World & Performance Sliders (`settings.rs`, `population.rs`, `rainrange.rs`, `LARP_LIGHT_REFRESH`)

### 1. Audit of Every Slider & Hook Mechanism

All hooks in `vodka-main/crates/larp-game/src/hooks.rs` are **hash-gated** (`BLAKE3 = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93"`, retail `game_scarlett_master.exe` 1.0.2.1 — the exact same build VIctory targets!) AND verify exact prologue / call-site bytes before patching (no blind pattern scanning, zero silent corruption on other builds).

We verified via workspace-wide search across `crates/` and `apps/` that **NONE of the RVAs below collide with any existing VIctory hook** (`mousehook`, `firstperson`, `vehicle`, `mapmouse`, `prompts`, `vehicle_notch`, `ps5_rumble`, `resolution`, `frame_rate`).

#### A. `SettingsManager` Hook Infrastructure (`vodka-main/crates/larp-game/src/hooks.rs:655-687, 1698-1713`; `vodka-main/apps/larp/src/hooks.rs:2089-2252`; `vodka-main/crates/larp-hle/src/settings.rs:753-1092`)
- **Detours (build `b99f876b`):**
  - `frame_settings_mgr_apply` at RVA `0x1D7_0C40` (12B prologue verified) — intercepts the `0x6F8`-byte settings block before the title makes it current (boot apply + every subsequent commit).
  - `frame_settings_mgr_needs_update` at RVA `0x4F_6C90` (8B prologue verified) — queried every frame on the job graph's condition node before the update job runs. When a live setting is queued (`QUEUED` atomic), `asking(manager)` checks `pending_flag_at` (`+0x2488`) and `restart_flag_at` (`+0x248B`) are both 0, copies `current_at` (`+0x848`, `0x6F8` bytes), mutates the field(s), and invokes the title's own `frame_settings_mgr_set(manager, &copy)` via vtable slot `+0x40`!
  - Optional diagnostics counter: `frame_settings_mgr_update` at RVA `0xCA_B420`.
- **Why this is cleaner & safer than raw memory pokes:** It uses the title's own settings state machine (`When::Now` commits via pending block immediately; `When::Reset` triggers the title's own clean frame-boundary renderer reset & 48 callbacks when needed).

#### B. Draw Distance (`LARP_DRAW_SCALE` → `Target::DrawScale`)
- **Code:** `vodka-main/crates/larp-game/src/settings.rs:305-317, 599-607`; `vodka-main/crates/larp-hle/src/settings.rs:686-744`.
- **Mechanism:** Composite live (`When::Now`) modifier operating on three fields of the `0x6F8` settings block relative to their captured title defaults (`o.title`):
  - `lod_scale` (`+0x524`, `F32`): `(base * s).clamp(0.15, 4.0)`
  - `grass_lod` (`+0x518`, `F32`): `(base * s).clamp(0.10, 4.0)`
  - `small_cull_threshold` (`+0x55C`, `F32`): for `s < 1.0`, raises culling aggressively via `(base / s).min(4.0)` (or `((1.0 - s) * 2.5).clamp(0.0, 4.0)` if `base == 0.0`); leaves `base` untouched for `s >= 1.0`.
- **Range:** `20%..=150%` (`0.20..=1.50`), default `100%`. Cuts CPU draw-call submission load live with **0% cache impact**.

#### C. Crowd Density (`LARP_CROWD_DENSITY`) & Traffic Density (`LARP_TRAFFIC_DENSITY`)
- **Code:** `vodka-main/crates/larp-hle/src/population.rs` (264 lines); `vodka-main/crates/larp-game/src/hooks.rs:2103-2134, 2261-2275`; `vodka-main/apps/larp/src/hooks.rs:2798-2890`.
- **Mechanism:** 5 naked x64 detours wrapping population density float getters (all returning `f32` in `xmm0`):
  - Crowd group (3 hooks): `ped_desired_scale` (`0x4_0580`), `ped_density` (`0x4ED_4F00`, RIP-rel at +4), `ped_scenario_density` (`0xE_9F40`, RIP-rel at +4).
  - Traffic group (2 hooks): `vehicle_density` (`0x513_F300`, RIP-rel at +4), `vehicle_parked_density` (`0x4F5_66A0`, RIP-rel at +4).
  - Trampoline (`hooks.rs:2812-2822`): `pushfq; sub rsp, 0x20; call qword ptr [rip + orig]; vmulss xmm0, xmm0, dword ptr [rip + scale]; add rsp, 0x20; popfq; ret`.
- **Safety & Rollback Audit:**
  - Win64 ABI stack alignment is **exact** (`rsp % 16 == 8` on entry → `pushfq` aligns to 16 → `sub rsp, 0x20` preserves 16B alignment + 32B shadow space). Uses `vmulss` (safe on Zen 2/AVX target; matches game's own `vmovss` getters).
  - `ped_desired_scale` is clamped to `<= 1.0` (`s.min(1.0)` in `population.rs:80`) even when the user sets `125%–150%`, so the active ped pool capacity is never overflowed.
  - **Group-atomic degradation (`hooks.rs:2873-2889`):** If any hook in a group fails to install, `mark_hooked(crowd_ok, traffic_ok)` locks that group's scale atomics to `1.0f32` (`* 1.0` identity), neutralizing any partial hooks safely without crashing.
  - **Note on VIctory's `detour.rs`:** `crates/victory-loader/src/detour.rs:216` already supports `rip_relative` relocation and `iced-x86` whole-instruction validation, so all 5 detours port cleanly with zero loader changes!

#### D. Motion Blur Toggle (Title-Level vs Shader-Level)
- **Code:** `vodka-main/crates/larp-game/src/settings.rs:663-694`.
- **Mechanism:** **Strictly title-level** inside the `0x6F8` settings block (NOT a DXIL shader patch):
  - `motion_blur`: `+0x56C` (`Kind::Bool`, `When::Reset` — triggers clean renderer reset via `frame_settings_apply_motion_blur`).
  - `motion_blur_limit`: `+0x570` (`Kind::F32`, `When::Now`, default `16.0`, choices `4..32`).
  - `motion_blur_scale`: `+0x574` (`Kind::F32`, `When::Now`, default `1.0`, choices `0.25..2.0`).
- **Advantage:** Unlike shader-level post-FX disables (Domain V3.4), toggling Motion Blur causes **0% shader/pipeline cache invalidation** and genuinely skips the title's motion blur pass.

#### E. 20 FPS Cap & Live FPS-Cap Commit Fix vs VIctory's `frame_rate.rs`
- **VIctory today (`crates/victory-loader/src/frame_rate.rs:113-167`, `crates/victory-gpu/src/frame.rs:36-114`):**
  - When `VICTORY_FRAME_INTERVAL_MS` is set, VIctory **statically patches 3 sites at load time** (`0x1e0fc62`, `0x224359a`, `0x2241fdb`), replacing the title's `mov eax, [reg+210h]` reads of `video.frameRateLimit` (block `+0x660` = system part `+0x450 + 0x210`) with hardcoded immediate `mov eax, rate; nop` instructions.
  - `victory-gpu/src/frame.rs` also freezes the clock interval in a `OnceLock` (`VICTORY_FRAME_INTERVAL_MS`), ignoring any subsequent `SetFrameIntervalX` from the title.
  - VIctory's `frame_rate.rs` *already* computes `title_interval_us(20, false) == 50000` (20 FPS works statically), and uniquely supports `VICTORY_FRAME_INTERVAL_MS=0` (completely uncapped / no-wait clock + `1000` sim rate) and `VICTORY_TITLE_FPS=off`.
- **VODKA's approach (`vodka-main/crates/larp-game/src/settings.rs:407-418`, `vodka-main/crates/larp-hle/src/settings.rs:1047-1069`, `vodka-main/crates/larp-gpu/src/frame.rs:72-125`):**
  - Sets `video.frameRateLimit` at `+0x660` (`Kind::U32`, `When::Now`, choices `20, 30, 40, 60`, env `LARP_FRAME_RATE` accepts `1..=1000`) through `SettingsManager` — no static code patching of the 3 sites!
  - **Live FPS-Cap Commit Fix (issue `#219`, `vodka-main/crates/larp-gpu/src/frame.rs:72-125`):** When changing `frame_rate` live, the title's `frame_settings_apply_display_q` reads the *previous* rate and calls `SetFrameIntervalX` with the stale interval right before committing the new block, causing a 1-change lag where the cap appears stuck on the previous value. VODKA fixes this with `apply_live_fps(Some(fps))` right before `set(manager, block)`: it immediately updates the host frame clock to `round(1e6 / fps)` µs AND sets a 4-frame guard window (`LIVE_OVERRIDE_US` / `LIVE_OVERRIDE_UNTIL = FRAME + 4`) so `effective_interval_us()` ignores stale `SetFrameIntervalX` calls during the commit window!
- **CRITICAL CONFLICT & Resolution in VIctory:**
  - If `victory_loader::frame_rate::apply()` statically overwrites the 3 `[reg+210h]` loads, live `+0x660` writes via `SettingsManager` will have **no effect on the title's internal limiter or simulation timer step**!
  - **Clean resolution:** When `VICTORY_FRAME_RATE` (live/settings-block mode: `20/30/40/60` or `1..=1000`) is used on build `b99f876b`, let `SettingsManager` + `frame::apply_live_fps()` drive it and **skip** `frame_rate::apply()`'s static patches. Keep `frame_rate::apply()` + `VICTORY_FRAME_INTERVAL_MS=0` solely when the user requests **uncapped / no-wait** (`0 ms`) or `VICTORY_TITLE_FPS=off`, or on unhooked builds! Also port VODKA's `apply_live_fps()` guard into `crates/victory-gpu/src/frame.rs` (and note: if `VICTORY_FRAME_INTERVAL_MS` is unset, allow `apply_live_fps` to override `set_interval`).
  - Similarly, `crates/victory-loader/src/resolution.rs` (`OUTPUT` at `0x224352b`) does **not** collide by RVA with `frame_settings_mgr_apply` (`0x1D7_0C40`), so leave resolution handling to VIctory's `resolution.rs` and do **not** let `SettingsManager` overwrite `0x654/0x658` when `VICTORY_OUTPUT` is set.

#### F. `rainrange.rs` (`RainHeightRange` Rendering Bugfix)
- **Code:** `vodka-main/crates/larp-hle/src/rainrange.rs` (106 lines); `vodka-main/crates/larp-game/src/hooks.rs:1945-1953`; `vodka-main/apps/larp/src/hooks.rs:2136-2201`.
- **Root Cause & Fix:** During rain, `pass_rain_collision_render_prepare_q` (RVA `0x200_E050`) snapshots the camera view for the top-down rain collision depth map, but forgets to snapshot the vertical height range `(top, bottom)` at `phase + 0xF50`. Later, `pass_weathering_heightmap_build` calls `pass_rain_collision_phase_get()` at RVAs `0x359_DEFD` and `0x359_DF10` and reads `[rax + 0xF50]`/`[rax + 0xF54]` — which the next game tick may already have overwritten, causing 1-frame ground-fog jumps whenever rain height bounds move.
- **Mechanism:** Detour `0x200_E050` to snapshot the two `f32`s into `static RANGE: [AtomicU32; 2]`, and redirect the two 5-byte `E8` call sites (`0x359_DEFD`, `0x359_DF10`) to return `RANGE.as_ptr() - 0xF50`. Both call sites' 5 bytes are verified *before* installing the detour (in VIctory, use `crates/victory-loader/src/callhook.rs` / `patch()` and roll back call site #1 if #2 ever fails instead of panicking). Zero conflicts, high visual polish!

#### G. `LARP_LIGHT_REFRESH` — Important Architectural Misnomer Clarification
- **Actual Code:** `vodka-main/crates/larp-gpu/src/watch.rs:959, 1052, 1089, 1468-1479, 1547, 1624`.
- **Finding:** `LARP_LIGHT_REFRESH` (default **ON** unless `LARP_LIGHT_REFRESH=0`) has **nothing to do with world lighting or live game settings**. It is the switch for VODKA's lock-free `PUBLISHED` 64 KiB block clean-bitmap fast path in `watch.rs` (`clean_guarded_or_journal()`, `writes_guarded_marked()`, `publish_clean()`, `known_view()`), avoiding `GUARDS` RwLock acquisition on clean guarded `MEM_MAPPED` view spans.
- **Action:** Track and evaluate under **Domain V1.7 (`watch.rs`)**, not Domain V6.

### 2. Synergy with VIctory's Existing `live.toml` Channel
VIctory **already has** an atomic `live.toml` channel (`crates/victory-hle/src/live.rs`, 118 lines; `apps/victory-launcher/src/live.rs`, 87 lines) polling every `500 ms` (currently handling `texture_detail`). Extending `live.rs` to accept:
- `draw_scale = 0.20..1.50`
- `crowd_density = 0.0..1.5`
- `traffic_density = 0.0..1.5`
- `frame_rate = 20|30|40|60`
- `motion_blur = 0|1` (plus `motion_blur_scale`)
gives VIctory **immediate live world/performance sliders from the Win32 launcher** (on a 2nd monitor or Alt+Tab) with **~200 LOC total**, zero `settings.ini` duplication, and zero dependency on the F10 overlay menu!

---

## V6.3 — In-Game `F10` Settings Menu (`larp-hle/src/settings/*`)

### 1. Architecture & Coupling Analysis
- **Files & Footprint:**
  - `vodka-main/crates/larp-game/src/settings.rs` (896 lines, 47 KB): ~85 settings (`Picture` + `Untested` title block fields & layer options).
  - `vodka-main/crates/larp-hle/src/settings.rs` (1,241 lines, 48 KB): state machine, env precedence, `applying()` / `asking()` manager hooks, `ours()` / `ours_status()` dispatcher.
  - `vodka-main/crates/larp-hle/src/settings/file.rs` (180 lines): comment-preserving `settings.ini` reader/writer.
  - `vodka-main/crates/larp-hle/src/settings/menu.rs` (997 lines): 3-page (`Picture`, `Untested`, `Controls`) F10 menu renderer + key repeat + live KBM rebinding into `bindings.ini`.
  - **Total:** ~3,314 LOC + input-swallowing integration in `larp-hle/src/modules/gameinput.rs` + overlay `Place::Middle` in `larp-gpu/src/overlay.rs`.
- **Tight Coupling Points:**
  1. Calls **17 runtime setters/status getters** across `larp-gpu` and `larp-hle` (`reflex::set`, `framewarp::set_mode`, `dlssfg::ask/ask_generator`, `dlss::ask_upscaler/ask_scale/live/native_available`, `sharpen::ask/ask_mode`, `rr::ask`, `cardmem::ask_texture_drop`, `ask_display_mode`, `hdr::ask_hdr`, `shader_cache::ask_*`, `population::set_*`, `firstperson::set`, and `mnk::*` live keybind mutators in `menu.rs:325-456`). Most of these are currently startup `OnceLock`s in VIctory.
  2. Owns and writes `settings.ini` beside saves AND `bindings.ini` for controls — which would create a **3-way configuration conflict** with VIctory's `victory-launcher.toml` + `VICTORY_*` env vars (which VODKA marks as `"Fixed by env: not changed here"`, making almost every F10 option read-only whenever launched from VIctory's Win32 launcher!).

### 2. Honest ROI & Effort Assessment
- **Verdict:** **COMPLEMENTARY — DEFER FULL PORT (`P3`, Effort `XL`)**.
- **Why full F10 is low ROI for VIctory right now:**
  - Because `apps/victory-launcher` exports `VICTORY_*` environment variables on launch, any F10 menu following VODKA's env-wins precedence would display most graphics/upscaler options as locked `"Fixed by environment"` unless we completely re-architected the Win32 launcher to write `settings.ini` instead of env vars.
  - Porting ~17 live GPU/upscaler/swapchain re-init hooks just to make them toggleable from a pixel-art in-game menu has high regression risk (especially around Streamline/DLSS-G/FSR-FG frame-reset lifetimes) for marginal gain over our fast native Win32 launcher.
- **Recommended Lean Alternative (80% of the UX for 15% of the effort):**
  1. **Now (V6.1 + V6.2):** Ship **F9 Performance Overlay** + **Pipeline Banner** + **live `live.toml` sliders** (`texture_detail`, `draw_scale`, `crowd_density`, `traffic_density`, `frame_rate`, `motion_blur`) driven from our Win32 launcher + existing direct hotkeys (`F7` first-person, `F9` perf overlay, Alt+Enter display mode).
  2. **Optional Later (`P2`, Effort `M`, ~350 LOC):** Once V6.1 (`overlay.rs` `Place::Middle`) and V6.2 (`SettingsManager` + `population`) exist, add a **lean F10 Quick-Live HUD** exposing *only* the 6 truly live, zero-restart, non-Streamline sliders (`Frame-rate cap`, `Draw distance`, `Crowd density`, `Traffic density`, `Texture detail`, `First-person`) without `settings.ini` or the 60 `Untested` fields, writing changes straight back to `live.toml` so the Win32 launcher stays the single source of truth!

---

## V6.4 — Hang/Stall Watchdog, Hitch Logger & Crash Classifier

### 1. Component-by-Component Audit

| Component | VODKA (`vodka-main`) | VIctory (`windows10`) | Verdict & Notes |
|---|---|---|---|
| **Hang/Stall Watchdog (`stall.rs`)** | `crates/larp-gpu/src/stall.rs` (400 lines): 256 cache-line-aligned (`#[repr(align(64))]`) per-thread `Doing` slots + 100ms coarse clock + `watch.rs` lock `TAKER` tracking + `LARP_STALL_S` (default **20s**, `0` off). Writes directly to `stalls.log` before `tracing::warn!` (survives dead pipes) and triggers `dump_stacks()` at **20s** (before title's 30s watchdog kill!) and re-logs at **60s** (`3×`). | **None.** Only `VICTORY_STACKS_AT_KILL=1` (`crash.rs:510, 674`), which is opt-in, requires `diagnostics` feature, and only fires *after* the 30s watchdog writes `[0]`. | **NEW (P1, S)** — High diagnostic ROI for real-world hangs/deadlocks in release builds. |
| **Per-Frame Hitch Logger (`LARP_HITCH_MS`)** | `crates/larp-gpu/src/host.rs:1621-1651, 14250-14275`: 10 relaxed `AtomicU64` µs buckets (`present`, `dlssfg`, `prep`, `pre_prep`, `gpu_wait`, `thin_wait`, `reflex`, `frame_wait`, `heapfeed`, `pso_wait`) + `draws` + `making`. Logs one `tracing::warn!` whenever `dt_us >= LARP_HITCH_MS * 1000` (default **65 ms**, `0` off) outside startup compile. | **None.** VIctory only logs 1-second averages (`copystat`) or 5s pace bands (`VICTORY_TIMER_LOG=1`, `frame.rs:248`). | **NEW (P1, S)** — Near-zero overhead (single atomic add on timed spans), immediately pinpoints stutter root causes in logs. |
| **Post-Exit Crash Classifier (`process.rs`)** | `launcher/src-tauri/src/process.rs:918-1113`: PID+timestamp-scoped `latest_crash_record()` over tail 64 KiB of `crashes.log` + live stdout/stderr capture (`fault` + `panic`). Classifies GPU resets (`0x887A0005..7`), pagefile `os error 1455`, LLVM OOM, `0xC0000409`/exit `101` (distinguishing Rust panic vs GPU failure vs unknown fast-fail), `0xC0000005` by exact faulting module (`amdxc64`, `nvwgf2umx`, `sl.interposer`, game watchdog `+0x2215c35\|+0x23cf683`), `0x80000003` by exact game RVA (`+0x3e42541` ttdb, `+0x2237178\|+0x2237320` appdata0, `+0x2219650` DLAA, `+0x1ce6e13\|+0x29defb1` corrupt RPF), `0xE06D7363` C++ throws + `title said:`, `0xC000001D`, exit `78` (no DXR). | **None.** `apps/victory-launcher/src/runner.rs:97-112` spawns `victory.exe` fire-and-forget and never inspects exit code or `crashes.log`. | **NEW (P0, S)** — Pure Rust, zero Tauri deps, ports directly into `apps/victory-launcher/`! |
| **Stack Dumper (`stacks.rs`)** | `crates/larp-loader/src/stacks.rs` (189 lines): queries `NtQueryInformationThread` & reads TEB **before** `SuspendThread` (thread-exit TEB UAF race!). | `crates/victory-loader/src/stacks.rs` (258 lines): calls `SuspendThread` **before** reading `NtQueryInformationThread` / TEB (`stacks.rs:143-166`), filters `NaN`/`inf` in `schedule()`, logs thread affinity! | **OURS-BETTER** — Keep ours! Simply remove `#[cfg(feature = "diagnostics")]` gate around `dump_stacks()` so `stall.rs` can invoke it in release builds. |
| **Crash Handler (`crash.rs`)** | `crates/larp-loader/src/crash.rs` (26 KB): VEH + UEF, C++ `thrown()`, `memory_at()`, `instruction_bytes()`, plus TLS block `+0x180..+0x1D0` dump on `0x80000003` (`crash.rs:506-523`). | `crates/victory-loader/src/crash.rs` (67 KB): already has everything above + `clzero` loop & `rdpru` emulation, `save_on_crash()`, `VICTORY_STACKS_AT_KILL=1`, rich unit tests. | **COMPLEMENTARY** — Keep ours; optionally add the 15-line `0x80000003` TLS dump if needed. |
| **Aftermath (`aftermath.rs`) & TDR (`tdr.rs`)** | `larp-gpu/src/aftermath.rs` (408 lines, SDK 2.27 API `0x21B`). **No `tdr.rs`.** | `crates/victory-gpu/src/aftermath.rs` (736 lines, identical SDK 2.27 API + `LoadLibraryExW` + tests) + `crates/victory-gpu/src/tdr.rs` (145 lines, checks `TdrLevel`/`TdrDelay`/`TdrDdiDelay`). | **OURS-BETTER / EQUIVALENT** — Keep ours as-is. |
| **Title Watchdog (`TITLE_WATCHDOG`)** | `LARP_TITLE_WATCHDOG=0` | `VICTORY_TITLE_WATCHDOG=0` (`apps/victory/src/run.rs:521-525, 736-820`) with clean RAII join guard. | **EQUIVALENT** — Keep ours. |

### 2. Bonus Bug Found During V6.4 Audit (`apps/victory/src/nvprofile.rs:453-459`)
- `apps/victory/src/nvprofile.rs:347-349` (`Drs::heap`) returns the raw NVDRS DWORD in **bytes** (e.g. `0x2000_0000` = 512 MiB, `0x4000_0000` = 1024 MiB), which `describe()` converts via `bytes >> 20` (`nvprofile.rs:427`).
- However, `current_heap_mb()` (`nvprofile.rs:456`) returns `drs.heap(handle).ok()` **without shifting `>> 20`**!
- Consequently, `apps/victory/src/advisor.rs:21` checks `mb < 1024` against raw bytes (`536_870_912 < 1024 == false`), silently missing profiles explicitly set to 512 MiB.
- **Fix (1 line):** `Some((handle, _)) => drs.heap(handle).ok().map(|v| v.map(|bytes| bytes >> 20))`.

### 3. Concrete Implementation Recipe (V6.4)
1. **Un-gate `victory_loader::stacks::dump_stacks()`** from `#[cfg(feature = "diagnostics")]` (keep `VICTORY_STACKS` schedule & `dump_stacks()` always available — zero runtime cost unless triggered).
2. **Port `stall.rs`** to `crates/victory-gpu/src/stall.rs` (`VICTORY_STALL_S`, default `20`, `0` disables):
   - Register `victory_gpu::stall::stacks_with(victory_loader::dump_stacks)` in `apps/victory/src/run.rs` before executing title code.
   - Start watchdog on first origin frame wait (`crates/victory-gpu/src/frame.rs:221`), write `stalls.log` inside `<data_dir>\7952987A\` (next to `crashes.log`), and instrument lock/wait points in `watch.rs`, `host.rs` (GPU fence waits / submission lock), and `pipeline/make.rs`.
   - Include `stalls.log` in `apps/victory/src/ziplogs.rs`!
3. **Add `VICTORY_HITCH_MS` (default `65`, `0` off)** in `crates/victory-gpu/src/host.rs`:
   - 8–10 relaxed `AtomicU64` slots (`present`, `fg`, `prep`, `submit_lock`, `gpu_wait`, `thin_wait`, `frame_wait`, `pso_wait`) accumulated via `note_hitch_us(slot, us)` and atomically swapped on each present in `FrameMeter::frame()`.
   - Suppress during startup pipeline hold (`!crate::pipeline::hold_present()`).
4. **Port Crash Classifier** to `apps/victory-launcher/src/crash_diag.rs`:
   - Pure Rust copy of `latest_crash_record()`, `fault_site()`, `diagnose_run()`, `diagnose_cpp_exception()`, and all unit tests from `vodka-main/launcher/src-tauri/src/process.rs:918-1237`.
   - Adapt prefixes for VIctory: accept both `"victory: "` and `"larp: "` headers, match VIctory's mapped title image filename (`victory-image-*.dll` / `game_scarlett_master.exe`), point at VIctory's `crashes.log` (`<data_dir>\7952987A\crashes.log`), remove `MFG-Unlocker` hints, and localize messages cleanly to match VIctory's Russian Win32 launcher UI.

---

## V6.5 — Native Win32 Launcher UX Upgrades & Skip List

### 1. Baseline: VIctory's Native Win32 Launcher (`apps/victory-launcher/`)
- **Strengths we MUST preserve:** Pure Rust + Win32 (`serde`, `toml`, `windows-sys`, `windows`), **zero Tauri, zero WebView2, zero Node/JS**, instant launch, tiny binary (~1 MB), 8 organized tabs (`ui.rs:1544-1551`), already supports:
  - Streamline SDK pre-launch check (`ui.rs:1261-1283`)
  - HAGS status label + pre-launch warning when DLSS FG is enabled (`config.rs:2524-2579`, `ui.rs:1284-1294, 1608-1613`)
  - `nv-profile` Show / 1024 MB / 2048 MB / Remove buttons on Tab 3 (`ui.rs:1725-1730`, `runner.rs:180-273` using `ShellExecuteW("runas")`)
  - Live `live.toml` push button + `zip-logs` button on Tab 6 (`ui.rs:1849-1850`)
  - Stale cache inspection & cleanup (`runner.rs:280-352`)

### 2. High-Value Native Win32 Additions (Porting Logic Only, Using Direct Win32 APIs)

> **Engineering Note:** VODKA's `pcsetup.rs` spawns `reg.exe`, `tasklist.exe`, and `powershell.exe` (`Get-PSDrive`) for read-only checks (`pcsetup.rs:79-107, 795-799`). In VIctory's native Win32 launcher, implement **all read-only checks via direct Win32 APIs** (`RegGetValueW`, `GetDiskFreeSpaceExW`, `GlobalMemoryStatusEx`, `CreateToolhelp32Snapshot`, DXGI) — zero child-process spawning, <2 ms total runtime, zero AV/console flicker!

1. **Pre-Launch Pagefile Check Across All Drives (`pcsetup.rs:221-357`) — Priority `P0`, Effort `S`:**
   - Read `HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Memory Management`:
     - `PagingFiles` (`RRF_RT_REG_MULTI_SZ`) and `ExistingPageFiles` (`RRF_RT_REG_MULTI_SZ`) via `RegGetValueW`.
   - Reuse VODKA's battle-tested pure-Rust parser (`parse_pagefile`, `fixed_pagefile`, `managed_pagefile_drives`, `pcsetup.rs:231-306`, including `#236` handling non-`C:` pagefile drives and `\??\` prefixes + deduplication!).
   - Query physical RAM via `GlobalMemoryStatusEx` and free space on each managed pagefile drive via `GetDiskFreeSpaceExW` (instead of PowerShell `Get-PSDrive`!).
   - **Thresholds:**
     - `Pagefile::None` or `Pagefile::Custom(mb)` where `mb < max(16 GiB, 36 GiB - RAM)` → Pre-launch `MB_YESNO | MB_ICONWARNING` explaining `os error 1455` / `0xC0000409` risk, with optional one-click fix (setting `System Managed` via elevated prompt).
     - `Pagefile::Managed` where max free space across managed drives `< 20 GiB` → Warn user to free disk space on that drive.

2. **HAGS Check Bugfix (`apps/victory-launcher/src/config.rs:2569-2573`) — Priority `P0`, Effort `S`:**
   - **Bug found in VIctory:** `hags_enabled()` currently returns `Some(false)` whenever `HwSchMode` is absent from registry (`else { Some(false) }`). Per VODKA `#269` (`pcsetup.rs:574-582`), a missing `HwSchMode` value does *not* guarantee HAGS is off (Windows 11 defaults HAGS on without always writing the value).
   - **Fix:** Return `Some(true)` for `data == 2`, `Some(false)` **only** for `data == 1`, and `None` otherwise! Optionally offer a "Включить HAGS (Admin, нужна перезагрузка)" button next to the Tab 0 label when `Some(false)` (writes `HwSchMode = 2` DWORD).

3. **Automatic `nv-profile` Check on Play (`process.rs:125-144`, `larp-gpu/src/nvprofile.rs:397-430`) — Priority `P0`, Effort `S`:**
   - Add `--check` flag to `victory nv-profile` (`apps/victory/src/main.rs`, `nvprofile.rs`) returning structured exit codes matching VODKA:
     - `0` = NVIDIA shader heap already `>= 1024 MiB`
     - `2` = NVIDIA GPU present, shader heap unset or `< 1024 MiB` (needs Admin UAC)
     - `3` = non-NVIDIA GPU / `nvapi64.dll` absent (nothing to do)
     - `1` = error
   - In `apps/victory-launcher/src/ui.rs` (`ID_BTN_LAUNCH`), run `victory.exe nv-profile --check` with `CREATE_NO_WINDOW` (<10 ms). If exit code `== 2`, show a clear `MessageBoxW` (`MB_YESNOCANCEL | MB_ICONWARNING`):
     - **Yes:** invoke existing `runner::run_nv_profile(..., Apply(recommended_mb))` (1024 MB for `<= 10 GB` VRAM, 2048 MB for `>= 12 GB` VRAM) via UAC `ShellExecuteW("runas")` and continue launch.
     - **No:** launch anyway without changing driver settings.
     - **Cancel:** return to launcher.
   - Add a `skip_nvprofile_prompt: bool` config option (unchecked by default) so users who decline aren't nagged repeatedly if desired.

4. **Friendly Post-Crash Summary Popup & Log Reader on Non-Zero Exit (`process.rs:792-1113`) — Priority `P0`, Effort `S`:**
   - Change `apps/victory-launcher/src/runner.rs:97-112` so `launch_game()` hands the spawned `Child` + `(pid, started_unix, log_path, data_dir)` to a lightweight background monitor thread (keeping the Win32 UI thread 100% responsive!).
   - When `child.wait()` finishes with a non-zero exit code:
     - Read the PID/timestamp-scoped record from `<data_dir>\7952987A\crashes.log` (and tail of `last-run-prof-rt.log` if `profile_log` was enabled).
     - Run `crash_diag::diagnose_run()` (from V6.4c).
     - Post `WM_APP + 1` to the launcher `HWND` carrying the boxed diagnosis string so the UI thread updates the status bar and opens a clean Win32 `MessageBoxW` showing:
       - Human-readable root cause & concrete fix (VRAM OOM vs pagefile 1455 vs `0x887A0005/6` GPU reset vs `0xC0000005` driver/game vs `0x80000003` missing RPF/ttdb vs 30s watchdog vs Rust panic).
       - Offer `MB_YESNO`: *"Открыть папку с логами / собрать zip-архив логов?"*

5. **Atomic Save Import Helper (`save_import.rs` + `pcsetup.rs:905-964`) — Priority `P2`, Effort `S`:**
   - Port `vodka-main/launcher/src-tauri/src/save_import.rs` (358 lines, zero Tauri deps!) directly to `apps/victory-launcher/src/save_import.rs`:
     - Validates `SARC*` legacy and `SARC*~*/v<N>/{manifest, 0}` story slots (`story_slots()`).
     - Rejects symlinks and Windows directory junctions (`FILE_ATTRIBUTE_REPARSE_POINT`, `0x400`) and overlapping/nested source/dest paths.
     - Stages full copy inside a temp dir on the destination volume, backs up existing `<data_dir>\7952987A\saves` to `saves-backup-<timestamp>`, atomically renames staged dir into place, and automatically rolls back the backup if the final rename fails!
     - Auto-discovers `%LOCALAPPDATA%\larp\data`, `%LOCALAPPDATA%\vodka\data`, or any user-picked folder via our existing Win32 folder dialog (`browse_folder`), exposed via a single `"Импорт сохранений..."` button on Tab 6 (`Удобства`).
   - Note: `victory-launcher/Cargo.toml` does not need `tempfile` — a unique sibling staging dir `saves-staging-<pid>-<nanos>` removed on Drop keeps dependencies at zero!

6. **Optional One-Click "Проверить ПК" (PC Health Summary) Dialog on Tab 3 — Priority `P2`, Effort `S`:**
   - Runs in <10 ms via pure Win32 APIs and displays a compact report in a modal/status box:
     - GPU name, VRAM, NVIDIA driver version via DXGI `CheckInterfaceSupport` (`>= 572.16` check, `pcsetup.rs:181-212`).
     - Multi-GPU Windows `UserGpuPreferences` (`GpuPreference=2;` check & one-click non-admin HKCU write, `pcsetup.rs:429-541`).
     - Critical game files check (`MZ` header on `game_scarlett_master.exe`, `appdata0.rpf`, `data\ttdb\graphics\ttdb_graphics.ttpf`, `pcsetup.rs:585-616`).
     - Running conflicting controller remappers (`ds4windows.exe`, `dsx.exe`, `rewasd.exe`, `x360ce.exe`, `joytokey.exe`, `antimicrox.exe`) & overlays (`rtss.exe`, `msiafterburner.exe`) via `CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS)`.
     - Pagefile + HAGS + `nv-profile` + cache-drive free space (`>= 20 GB`) + RAM (`>= 16 GB`).

### 3. Explicit Skip List & Technical Rationale

| Feature in VODKA | Verdict | Rationale for Skipping in VIctory |
|---|---|---|
| **Tauri 2 / WebView2 / JS Frontend Launcher** (`vodka-main/launcher/`) | **SKIP** | Adds ~200+ crates (`tauri`, `reqwest`, `rustls`, `zip`), Node/Vite build pipeline, Edge WebView2 runtime dependency (frequently missing or broken on Windows 10 LTSC / stripped installs), and ~100 MB idle RAM. VIctory's native Win32 Rust launcher (`apps/victory-launcher/`) already provides 8 tabs, live `live.toml`, zero external runtimes, instant startup, and ~4 MB RAM footprint. |
| **`MFG-Unlocker` (`LARP_MFG_UNLOCKER`, `MFGUnlocker.dll`, `RTX40MFG-UI.ini`)** (`streamline.rs:386-456`, `process.rs:160-221`) | **SKIP** | Closed-source third-party NGX binary hook DLL that forcibly overrides Streamline FG multipliers. Even VODKA's own code documents severe instability: crashes when paired with DLSS INT8 (`streamline.rs:390-395, 443-448`), frequent `0xC0000005` & `0xE06D7363` faults (`process.rs:1040, 1106`), requires INI patching to suppress its popup (`RTX40MFG-UI.ini`), and triggers AV heuristics. VIctory supports official NVIDIA DLSS-G + AMD FSR 3 FG (and can cleanly add Intel XeSS FG under Domain V2.2 without binary hacks). |
| **Unconditional `.asi` / ViceHook Exe-Adjacent Mod Injection** (`vodka-main/apps/larp/src/mods.rs:1-222`) | **SKIP** | Auto-loading arbitrary unsigned `.dll`/`.asi` files from `mods\` next to the executable (with `ViceHook.dll` chaining) is a major crash and security vector (hooks colliding with VIctory's detours, unsigned code execution on drop-in). VIctory already has a strictly scoped opt-in `%LOCALAPPDATA%\victory\mods` `.dll`-only loader with `VICTORY_NO_MODS=1` (`apps/victory/src/main.rs:414-449`) — keep it as-is unless explicitly requested. |
| **Foreign `shader-replace/` Pack Audit** (`pcsetup.rs:618-738`) | **SKIP** | VIctory intentionally does not ship a `shader-replace/` directory of game-derived HLSL/DXIL dumps (`xtask/src/policy.rs` Rule #1), so auditing a `shader-replace/` folder is not applicable. |

---

## Recommended Implementation Order (Domain V6)

1. **Wave V6-A (P0 — Immediate Reliability & UX, ~1–2 days):**
   - Fix `current_heap_mb()` `>> 20` bug in `apps/victory/src/nvprofile.rs:456` + add `nv-profile --check` exit codes (`0/1/2/3`).
   - Fix `hags_enabled()` missing-key bug in `apps/victory-launcher/src/config.rs:2569`.
   - Add Win32 pre-launch **Pagefile check** (`pc_check.rs`) + automatic **`nv-profile` check on Play**.
   - Add **background exit monitor + Crash Classifier (`crash_diag.rs`)** popup in `apps/victory-launcher/src/{runner.rs, ui.rs}`.
2. **Wave V6-B (P1 — Diagnostics & Bugfixes, ~2–3 days):**
   - Un-gate `victory_loader::stacks::dump_stacks()` + port **`stall.rs` (20s stall watchdog + `stalls.log`)** + add `stalls.log` to `ziplogs.rs`.
   - Add **`VICTORY_HITCH_MS` (65ms 10-slot hitch logger)** in `victory-gpu/src/host.rs`.
   - Port **`rainrange.rs`** (rain fog-jump race fix) + **`population.rs`** (live Crowd & Traffic density sliders wired into `VICTORY_*` + `live.toml`).
3. **Wave V6-C (P1 — In-Game HUD & Live Settings Block, ~3–4 days):**
   - Add `hdr::pq_word()` + port **F9 Performance Overlay (`overlay/{mod, font, perf}.rs`)** + **Pipeline Compilation Banner (`Place::Top`)**, wired into both `Host::present` and Streamline/FSR FG presents.
   - Port **`SettingsManager` hook (`0x1D7_0C40`, `0x4F_6C90`)** + **`DrawScale`**, **Title Motion Blur**, and **live FPS-cap (`20/30/40/60` + `frame::apply_live_fps()`)**, reconciling cleanly with `victory-loader/src/frame_rate.rs` and exposing all live sliders via `live.toml` + Win32 launcher.
4. **Wave V6-D (P2 — Polish, Optional):**
   - Port **Atomic Save Import (`save_import.rs`)** + one-click **"Проверить ПК"** Win32 health dialog (multi-GPU pref, driver version, remappers/overlays, game files).
   - Keep full **F10 menu (`V6.3`) deferred (`P3`)**; optionally build a lean 6-slider F10 Quick-Live HUD backed by `live.toml` only if gamepad-only users request it.

