# Domain D5 Audit Report: Camera FOV, Zero-Shader ScreenFX, KBM/Flight/Trigger Controls, Prompts & DualSense

**Scope:** `larp-main/` (v1.3.x) & `vodka-main/` (v0.7.0) vs current working tree (`crates/victory-hle/`, `crates/victory-game/`, `crates/victory-formats/`, `crates/victory-ultrawide/`, `crates/victory-shader/`, `apps/victory/`, `apps/victory-launcher/`).  
**Target:** Windows 10 22H2 x64, RTX 4080 Super, Ryzen 7 7800X3D.  
**Protected `OURS-BETTER` invariants (preserved in all blueprints below):** Raw Input keyboard window (`VICTORY_RAW_KEYS`), `taps.rs`, `VICTORY_LMB_MELEE`, `VICTORY_ADS_SENS`, `flight_mouse` + custom `flight_*`, `padtape`, DualSense 5-LED player bar + BT seq + BT CRC-32 + capacitive touchpad map, live `VICTORY_PROMPTS=auto`.

---

## Executive Priority Summary

| # | Item | Source | Verdict | Priority |
|---|---|---|---|---|
| 1a | 4-View Camera FOV (`fov.rs`) | `larp-main` | **NEW / UPSTREAM-BETTER** | **P0** |
| 1b | 1P-only Camera FOV (`first_person_fov.rs`) | `vodka-main` | **SKIP** (superseded by 1a) | **SKIP** |
| 2 | Zero-Shader ScreenFX (`screenfx.rs`: vignette/film_grain/lens_flares) | `larp-main` | **NEW / COMPLEMENTARY** | **P0** |
| 3a | GFx Character ID Collision & Bounds Fix (`gfx.rs`) | `vodka-main` + `larp-main` | **UPSTREAM-BETTER (Bugfix)** | **P0** |
| 4a | Mouse Input Long-Frame Hitch (`#824`) & Short-Click Latch (`#532`) | `vodka-main` | **UPSTREAM-BETTER (Bugfix)** | **P0** |
| 3b | Vector Mouse Prompt Icons (`mouse_icons.rs`) + Multi-Control Keycaps | `larp-main` | **NEW** | **P1** |
| 4b | Smooth Exponential Keyboard Steering (`VICTORY_SMOOTH_STEERING`) | `larp-main` | **NEW** | **P1** |
| 4c | Default Keyboard Aircraft Controls (`#656/#896`: W/S, Shift/Ctrl, G) | `vodka-main` | **COMPLEMENTARY** | **P1** |
| 4d | Independent Keyboard LT/RT Analog Triggers (`#667`) | `vodka-main` | **NEW** | **P1** |
| 4e | Driving/Motorcycle Bindings, Auto-Sprint & Layout-Following Prompts (`#920`) | `vodka-main` | **UPSTREAM-BETTER** | **P1** |
| 4f | IME Detach (`VICTORY_IME_DETACH`) | `larp-main` | **NEW** | **P1** |
| 5a | Zero Vibration/Haptics Strength Respect + Generation Counter (`feedback.rs`) | `vodka-main` | **NEW** | **P1** |
| 5b | Auto HID PlayStation Alongside Idle Pads + Single-Pad Rumble (`#898`) | `vodka-main` | **UPSTREAM-BETTER** | **P1** |
| 3c | Nintendo Switch Prompt Icons (`nintendo.rs`) | `larp-main` | **NEW** | **P2** |
| 4g | Mouse Wheel Radial Panel Stepping (`#5304`) | `larp-main` | **NEW** | **P2** |
| 4h | Map Drag Invert (`VICTORY_MAP_DRAG_INVERT`) | `larp-main` | **NEW** | **P2** |
| 4i | Robust Pad-Gesture Cursor Auto-Hide (`pad_cursor.rs`) | `larp-main` | **UPSTREAM-BETTER** | **P2** |
| 5c | `LARP_DS_SDL` (`Auto`/`Native`/`SDL` via `SDL3.dll`) | `vodka-main` | **SKIP** (or P2 opt-in) | **SKIP** |

---

## 1. Camera FOV — Direct Comparison

### 1a. `larp-main/crates/larp-hle/src/fov.rs` — **Verdict: `NEW` / `UPSTREAM-BETTER` | Priority: `P0`**
- **Upstream:** `larp-main/crates/larp-hle/src/fov.rs:1-233`, `larp-main/crates/larp-game/src/settings.rs:266-280, 632-635`.
- **Target:** New `crates/victory-hle/src/fov.rs`, plus wiring in `crates/victory-hle/src/{lib.rs, vehicle.rs, live.rs}`, `apps/victory/src/run.rs`, `apps/victory-launcher/src/{config.rs, live.rs, ui.rs}`.
- **Why it clearly beats `vodka-main`:**
  - Single clean call-site hook (build 1.0.2.1 `b99f876b74d4a77f`): `victory_loader::callhook::redirect_call(base + 0x04a2_4896, base + 0x0087_4e80, making_viewport)` — intercepts the exact call copying the camera frame (`rdx`, vertical FOV `f32` at `+0x50`) into the main viewport (`rcx`).
  - 4 independent views: `CHOSEN: [AtomicU32; 4]` (`ThirdOnFoot`, `ThirdVehicle`, `FirstOnFoot`, `FirstVehicle`), stored as 16:9 horizontal degrees (`0` = Default, slider `80..=120`).
  - Zero compounding & full pipeline propagation (projection, culling, DLSS, FG camera all follow viewport).
  - Cutscene-safe & scope-safe (`vehicle::is_cinematic_camera_active()`, `EASE_SECONDS = 0.15`, `TITLE_VERTICAL = 50.0`, `ZOOM_VERTICAL = 20.0`, `WIDEST_VERTICAL = 130.0`).
- **Comparison vs `vodka-main/apps/larp/src/first_person_fov.rs` (`Verdict: SKIP`):** `vodka-main` is 1P-only (`VIEW_MODE == 2`), no 3P/vehicle split, no view-transition easing.
- **Interaction with `victory-ultrawide`:** Zero address conflict (`FOV_HOOK = 0x416324C` vs `0x04a2_4896`); Hor+ aspect scaling is 100% compatible; warn/guard if both `uw-options.ini` `fov_scale` and `VICTORY_FOV_*` are set.

---

## 2. Zero-Shader Screen Effects (`screenfx.rs`)

### `larp-main/crates/larp-hle/src/screenfx.rs` — **Verdict: `NEW` / `COMPLEMENTARY` | Priority: `P0`**
- **Upstream:** `larp-main/crates/larp-hle/src/screenfx.rs:1-359`.
- **Exact Hook (build 1.0.2.1):** `redirect_call(base + 0x0162_dda4, base + 0x0162_ddb0, building)` + `after_stub(built)`.
- Saves/neutralizes/restores per-frame timecycle entries (`base + 0x0ab4_8d40`):
  - **Vignette (`VICTORY_VIGNETTE=0`)**: `0x2e5` -> `0.0`, `0x2af..+9`, `0x2bb..+6`, `0x2c5..+9`, `0x2d1..+6` -> `1.0` + zeroes `VIGNETTE_TABLES = [0x0765_9a80, 0x0765_9b90]`.
  - **Film Grain (`VICTORY_FILM_GRAIN=0`)**: `0x28f` (`postfx_noise` -> `0.0`) — **BRAND NEW**.
  - **Lens Flares (`VICTORY_LENS_FLARES=0`)**: `0x33c` (`postfx_lens_flares_intensity` -> `0.0`) — **BRAND NEW**.
- Zero shader modification and zero cache invalidation; live toggleable via `live.toml`! Keep `postfx.rs` for DoF/Heat Haze and `apply_aim_vignette` for sniper/ADS spotmeter pulse.

---

## 3. Prompts (`gfx.rs` Fix, Vector Mouse Icons & Nintendo)

- **3a. `gfx.rs` Character ID Collision & Bounds Fix (`P0`):** Port full `DEFINES_CHARACTER` (25 SWF tags), `EXPORT_ASSETS`/`IMPORT_ASSETS`/`IMPORT_ASSETS_2` into `highest_character()`, bound placement-tag reads to `tag.body`, and add `END` tag validation (`ended.then_some(found)`).
- **3b. Vector Mouse Prompt Icons (`mouse_icons.rs`, `P1`):** 100% policy-compliant (55 KB pure Rust vector paths, max run 20 < 512). Replaces text `LMB`/`RMB`/`MMB`/`M4`/`M5` and unbound `(R)` with 3-layer `#FF3EA5` GFx vector mouse silhouettes + `MultiLayout` compositing.
- **3c. Nintendo Switch Prompts (`nintendo.rs`, `P2`):** Shared `redraw_as(...)` + `Style::Nintendo` (`VICTORY_PROMPTS=nintendo|switch`).

---

## 4. New KBM Controls & Fixes

- **4a. Long-Frame Mouse Hitch (`#824`) & Short-Click Latch (`#532`) (`P0`):**
  - `mousehook.rs`: add `last_motion_us: AtomicU64`, only discard stale motion on `gap >= 250ms` or (`gap > 100ms && now - last_motion_us > 100ms`).
  - `gameinput.rs`: replace plain `LATCHED` with `MouseButtons` (held + `PAD_PRESS` + `AIM_PRESS` + `TAP_KEEP_US = 500_000`).
- **4b. Smooth Exponential Keyboard Steering (`VICTORY_SMOOTH_STEERING`, `P1`):** First-order exponential filter (`tau=120ms` default, `30..=500ms`, `release=0.55x`, rest snap `0.01`, gap reset `250ms`) on digital `A`/`D` when `driving && !wheel && !map && !drag`.
- **4c. Default Keyboard Aircraft Controls (`#656/#896`, `P1`):** W/S throttle, Shift/Ctrl pitch, G landing gear + `pilot_native_actions` suppressing `QuickThrow` (`G`) in `Seat::Pilot` — preserving `OURS-BETTER` `flight_mouse` and explicit `flight_*` overrides.
- **4d. Independent Keyboard LT/RT Analog Triggers (`#667`, `P1`):** `TriggerMode` (`Off | Scripted | Manual(Seat)`) + `U`/`O` (50% hold) + `7`/`8`/`9`/`0` pressure ramp + `Alt` manual mode anywhere; gate `taps.rs` retention on `trigger_mode == Off`.
- **4e. Driving/Motorcycle Bindings, Auto-Sprint & Layout-Following Prompts (`#920`, `P1`):** `Horn = N`, suppress `LEFT_STICK` on `Ctrl`/`Shift` while driving, `Handbrake = Space`, `A = Shift, Enter`, `SprintMode` (`tap` default), `native_actions::read_layout()` + `DRIVE_PLATFORM` dynamic driving keycaps.
- **4f. IME Detach (`VICTORY_IME_DETACH`, `P1`):** `imm32.dll!ImmAssociateContextEx(hwnd, null, 0)` on `hook` & `WM_SETFOCUS` (default ON, opt-out `0`).
- **4g. `VICTORY_WHEEL_RADIAL_PANELS` (`#5304`, `P2`):** Opt-in wheel-to-`LB`/`RB` stepping inside radial wheel.
- **4h. `VICTORY_MAP_DRAG_INVERT` (`P2`):** Replace hardcoded `false` at `crates/victory-hle/src/mapmouse.rs:732`.
- **4i. `pad_cursor.rs` (`P2`):** Window-thread stationary-anchor auto-hide on pad gesture.

---

## 5. Controller / DualSense / Feedback Fixes

- **5a. `feedback.rs` (`P1`):** Atomic `GENERATION` counter (even=audible, odd=muted), read title strength `+0x230` in `settings.rs::applying`, clear triggers/haptics and call WASAPI `client.Stop()` + `client.Reset()` on mute.
- **5b. `#898` `AutoHid` + Single-Controller `MotorTarget` (`P1`):** Keep sampling native Sony HID alongside idle XInput pads (2-poll `HostOverlap` dedup against DS4Windows/Steam Input), route rumble only to active `MotorTarget` with explicit `(0,0)` handoff stop. Preserve DualSense 5-LED bar, BT seq, BT CRC-32, touchpad map.
- **5c. `LARP_DS_SDL` (`SKIP`):** No `SDL3.dll` in our tree; zero SDL/HID contention.
