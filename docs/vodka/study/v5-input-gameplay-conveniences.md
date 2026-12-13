# Domain V5 — Comparative Audit: Input, Raw Mouse, Native Actions, KBM/Vehicle Conveniences, Prompts & DualSense

- **Source compared:** `vodka-main/` (VODKA v0.6.3) vs **VIctory** (`windows10`, `crates/victory-{hle,game,loader,formats}`, `apps/victory`).
- **Build identity check:** Both repositories target the **exact same retail executable** — Xbox Series X master **1.0.2.1**, BLAKE3 `b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93` (`crates/victory-game/src/lib.rs:27`, `vodka-main/crates/larp-game/src/lib.rs:39`). All build-gated RVAs and prologues apply 1:1.
- **Shader / PSO Cache Impact:** **0% across all of Domain V5** (zero shader/pipeline/GPU key changes).
- **Critical Correction Discovered During Code Inspection:** Contrary to initial assumption, VIctory's `crates/victory-game/src/prompts*` currently selects **one static prompt style at startup** (`static STYLE: OnceLock<Style>` in `crates/victory-game/src/prompts/hook.rs:52`) and does **not** yet have live mid-session KBM ↔ PS5 ↔ Xbox switching (`abc.rs` / `LiveIcon` / `class_lookup` detour). Meanwhile, on DualSense (`hid.rs` + `playstation.rs` + `ps5_trigger.rs` + `haptics.rs` + `touchpad.rs`), VIctory is already more modular and **ahead** of VODKA in several areas (5-LED bar, BT sequence counter, BT input CRC-32, touchpad map pan/pinch, `FlushInstructionCache`), while VODKA fixes several real bugs we should cherry-pick (including a `DeviceInfo::rumble_motors = 0x3` vs `0xF` bug in VIctory!).

---

## Executive Summary Table

| Item ID | Feature | Verdict | Priority | Effort | Cache Impact | Target Files in VIctory |
|---|---|---|---|---|---|---|
| **V5.1a** | Dedicated `HWND_MESSAGE` Raw Mouse Thread (`RIDEV_INPUTSINK` + 1s ownership watchdog + opt-out) | **NEW** | **P0** | S | 0% | `crates/victory-hle/src/mousehook.rs`, `crates/victory-hle/src/modules/lifecycle.rs`, `crates/victory-hle/src/modules/gameinput.rs` |
| **V5.1b** | Lock-Free `AtomicPair` (`AtomicU64`) + `LookInputBlock` Lock Check (`TickLock`) + `same_tick` Camera Blending | **VODKA-BETTER** | **P0** | S | 0% | `crates/victory-hle/src/mousehook.rs`, `crates/victory-hle/src/modules/gameinput.rs` |
| **V5.1c** | Camera Turn-Rate Clamp Removal (`0x87_52D4`, 330°/s → NOP×6, opt-out `VICTORY_TURN_LIMIT=1`) for DLSS/FG Motion Vectors | **NEW** | **P0** | S | 0% | `crates/victory-game/src/lib.rs`, `apps/victory/src/run.rs` (uses existing `victory_loader::patch`) |
| **V5.2a** | 0 ms Read-Only Active-Context Minigame & Radio Right-Stick Detection (`INPUT_UPDATE` hook, `StickContext`) | **NEW** | **P1** | M | 0% | `crates/victory-hle/src/native_actions.rs` *(new)*, `crates/victory-hle/src/modules/gameinput.rs`, `apps/victory/src/run.rs` |
| **V5.2b** | Surgical Native RAGE Actions (`WheelUp`/`WheelDown` weapon switch, `H` headlights, `G` quick-throw/detonate, `X` shoulder swap, `Ctrl` dive, `RMB` car/boat aim) | **NEW** | **P1** | L | 0% | `crates/victory-hle/src/native_actions.rs` *(new)*, `crates/victory-hle/src/modules/gameinput.rs`, `crates/victory-hle/src/modules/lifecycle.rs` |
| **V5.2c** | `vehicle.rs` Upgrades: `Seat::BoatDriver`, Wheelchair Tag Check (`0xb9c8_d333`), `is_true_cinematic_camera_active()`, `map_active()` in `in_play()` | **COMPLEMENTARY** | **P1** | S | 0% | `crates/victory-hle/src/vehicle.rs` *(keep VIctory's `equipped_weapon_hash`/`is_unarmed`!)* |
| **V5.2d** | KBM/Vehicle Ergonomics & Fixes (horn on `Ctrl`, RMB no-brake/no-LB, `Space` handbrake/boat-jump/Auto-Drive/Quick-Nav, `Q`/`E` aircraft yaw default + `Space` fire, `Focus` LS+RS, unit-circle WASD, positional 360° stick, button latching & `WM_MOUSEACTIVATE` focus-click eat, `F5`/`F6`/`[`/`]`, `SprintMode`) | **COMPLEMENTARY** | **P1** | M | 0% | `crates/victory-hle/src/modules/gameinput.rs`, `crates/victory-hle/src/modules/lifecycle.rs`, `crates/victory-hle/src/mousehook.rs` *(keep VIctory's `taps.rs`, `VICTORY_LMB_MELEE`, `VICTORY_ADS_SENS`, `walk`, `flight_mouse`, `curve`/`full_at`, `padtape`!)* |
| **V5.3a** | Live Controls Hot-Reload Upgrades (`Arc<Controls>` + `CONFIG_REV` lock-free snapshot, two-read content debounce, human-readable key names / optional `bindings.ini`) | **COMPLEMENTARY** | **P2** | M | 0% | `crates/victory-hle/src/modules/gameinput.rs`, `apps/victory/src/run/prompts.rs` |
| **V5.3b** | `VICTORY_HIDE_PAD_CURSOR` (hide mouse cursor on gamepad activity, restore on mouse/keyboard/focus loss) | **NEW** | **P2** | S | 0% | `crates/victory-hle/src/modules/lifecycle.rs`, `crates/victory-hle/src/modules/gameinput.rs` |
| **V5.3c** | First-Menu Input Fix during Startup Compilation (`#756`/`#781`) | **SKIP** | — | — | 0% | N/A — VIctory never implements `holding_input()` startup input gating |
| **V5.3d** | First-Person View Toggle (`F7`) | **EQUIVALENT** *(minor standby polish)* | **P3** | S | 0% | `crates/victory-hle/src/firstperson.rs` *(optional: install hook in standby so `F7` works without starting in 1st-person)* |
| **V5.3e** | Zero-Alloc Keyboard Polling (`#2151`) + Extended Scan Codes (`0xE000`) + Async XInput Empty-Slot & Rumble Threads | **OURS-BETTER** *(keyboard raw input)* / **VODKA-BETTER** *(scan codes + async XInput)* | **P1** | S | 0% | `crates/victory-hle/src/modules/gameinput.rs` *(keep VIctory's Raw Input keyboard; port `extended_scan_code`, drop intermediate `Vec<u8>`, offload XInput empty-slot & rumble!)* |
| **V5.3f** | Menu Hover-to-Select (`UI_SCREENS_LOOP` + 9 `FWUI_*` + Settings header skip + scroll-edge clip) & Map Gamepad Coexistence (`MAP_CURSOR_ACTIVATE_SQ=4` + `on_pad_activity()`) | **COMPLEMENTARY** | **P1** | M | 0% | `crates/victory-hle/src/mapmouse.rs` *(keep VIctory's touchpad map pan/pinch!)*, `crates/victory-hle/src/modules/lifecycle.rs`, `crates/victory-hle/src/modules/gameinput.rs` |
| **V5.4a** | True Live Auto-Switching Prompts (KBM ↔ PS5 ↔ Xbox via `abc.rs` + `LiveIcon` + `class_lookup` detour `0x58f_2b90` + `LastInput` with `>0.25` stick / `>=4` mouse guards) | **VODKA-BETTER** | **P0** | M | 0% | `crates/victory-formats/src/{abc.rs,gfx.rs,lib.rs}`, `crates/victory-game/src/{lib.rs,prompts.rs,prompts/hook.rs}`, `crates/victory-hle/src/modules/gameinput.rs`, `apps/victory/src/run/prompts.rs` |
| **V5.4b** | Right-Stick `(R)` → `Mouse` / `M↑↓←→` Key-Cap Prompts in KBM Mode | **NEW** | **P1** | S | 0% | `crates/victory-game/src/prompts.rs` |
| **V5.4c** | DualSense/DS4 Core + Bugfixes (`DeviceInfo::rumble_motors = 0xF`, USB+BT MAC twin dedup, asleep BT probe fix, background HID scan + XInput-first remapper coexistence, unconditional startup/disconnect trigger clear `#1285`, DS4 dongle `0x0BA0`) | **COMPLEMENTARY** *(VIctory ahead on LEDs/BT-seq/CRC/touchpad-map/guards; VODKA has 6 real fixes)* | **P0** *(0xF + MAC dedup + asleep BT)* / **P1** *(scan thread + dongle)* | M | 0% | `crates/victory-hle/src/modules/gameinput.rs`, `crates/victory-hle/src/modules/gameinput/{hid.rs,playstation.rs}` *(keep VIctory's `haptics.rs`, `touchpad.rs`, `ps5_trigger.rs`, `ps5_rumble.rs`, `vehicle_notch.rs`!)* |
| **V5.4d** | Optional Dynamic `SDL3.dll` Generic Gamepad Backend (`sdl.rs` with Sony ignore hints) | **NEW** | **P3** | M | 0% | `crates/victory-hle/src/modules/gameinput/sdl.rs` *(optional future)* |

---

## Detailed Technical Audit

---

### V5.1 — Dedicated Raw Mouse `HWND_MESSAGE` Thread, `AtomicPair`, Camera Block Lock & Turn-Rate Clamp Removal

#### 1. Dedicated Raw Mouse `HWND_MESSAGE` Thread (`LARP_MOUSE_RAW_THREAD`)
- **VODKA (`vodka-main/crates/larp-hle/src/mouselook.rs:499-749`):**
  - Spawns `"vodka-raw-mouse"` at `THREAD_PRIORITY_ABOVE_NORMAL` (`mouselook.rs:536-553`).
  - Creates a hidden message-only window (`HWND_MESSAGE`, class `"VodkaRawMouseInput"`, `mouselook.rs:554-600`) and registers raw mouse input (`usUsagePage: 0x01, usUsage: 0x02, dwFlags: RIDEV_INPUTSINK, hwndTarget: hwnd`, `mouselook.rs:609-625`).
  - Runs a blocking `GetMessageW` loop (`mouselook.rs:630-638`), calling `raw_input(lparam)` immediately whenever `WM_INPUT && CAPTURED` (`mouselook.rs:513-515`) — accumulating 1000 Hz+ mouse reports in real time instead of stalling behind the title's once-per-frame `PeekMessageA` pump (which creates periodic zero-delta stalls and double-delta camera jumps at locked frame rates).
  - **Clean Ownership Watchdog (`mouselook.rs:602-608, 631-635, 682-749`):** Sets a 1000 ms `WM_TIMER` (`RAW_OWNER_TIMER`) calling `GetRegisteredRawInputDevices` (`raw_mouse_still_ours`). Because Windows enforces one raw-mouse registration target per process, if an overlay/mod/title steals the mouse registration, the thread cleanly clears `RAW_THREAD_ACTIVE` + `RAW_WINDOW`, destroys its hidden window, and hands back to the game-window pump without fighting over registration.
  - Opt-out via `LARP_MOUSE_RAW_THREAD=0` (`mouselook.rs:499-504`).
- **VIctory (`crates/victory-hle/src/modules/lifecycle.rs:432-481, 544-546`):**
  - Registers raw mouse (`dwFlags: 0, hwndTarget: hwnd`) directly on the **title's main window** inside `WM_ACTIVATE` (`lifecycle.rs:432-447, 551`) and processes `WM_INPUT` inside `window_proc` (`lifecycle.rs:544-546`).
  - Note: VIctory *already* uses an `HWND_MESSAGE` window for **keyboard** raw input (`crates/victory-hle/src/modules/gameinput.rs:2771-2864`), just not for the mouse!
- **Verdict:** **NEW — P0 (Effort S).**
- **Implementation Recipe:**
  - Port `start_raw_input_thread()`, `raw_wndproc()`, `raw_mouse_still_ours()`, and `registered_raw_devices()` into `crates/victory-hle/src/mousehook.rs` (or a small helper module shared by `mousehook` and `gameinput`, gated by opt-out `VICTORY_MOUSE_RAW_THREAD=0`, active whenever `gameinput::mouse_look_active()`).
  - Crucial integration detail: unlike VODKA (which only starts the raw thread inside `mouselook::install`), VIctory should start it whenever `gameinput::mouse_look_active()` is true — benefiting **both** direct 1:1 `mousehook` and emulated right-stick mouse look!
  - In `raw_wndproc`, guard by `gameinput::mouse_look_active() && !crate::mapmouse::has_mouse() && focused()` before feeding `gameinput::mouse_moved`, `mousehook::add_motion`, `vehicle::note_mouse_motion()`, and `gameinput::note_input` (with `>= 4`-count threshold).
  - In `lifecycle.rs:432-447` and `544-546`, skip `mouse_input(hwnd)` and `WM_INPUT` handling while `RAW_THREAD_ACTIVE` is true (preserving automatic fallback if `VICTORY_MOUSE_RAW_THREAD=0` or another component takes ownership).

#### 2. Lock-Free `AtomicPair` + `LookInputBlock` Lock Check (`TickLock`) + `same_tick` Camera Latch
- **VODKA (`vodka-main/crates/larp-hle/src/mouselook.rs:63-102, 227-264, 302-347`):**
  - **`AtomicPair(AtomicU64)` (`mouselook.rs:63-102`):** Packs `(dx: i32, dy: i32)` into a single `u64` (`u64::from(dx as u32) | (u64::from(dy as u32) << 32)`). `add()` uses a lock-free `compare_exchange_weak` loop with per-lane `wrapping_add` (zero carry leak between lanes); `take()` drains both axes indivisibly with `self.0.swap(0, AcqRel)` — eliminating diagonal tearing when a 1000 Hz+ raw-mouse thread races `look_returned`.
  - **`LookInputBlock` lock check + `TickLock` (`mouselook.rs:227-264, 322-347`):** Reads `[block + 0x34c]` (`u32` count), `[block + 0x20..+0x28]`, and `[block + 0x30..+0x38]` (`f32` scales). When `count == 0 || (s20 == 0 && s24 == 0) || (s30 == 0 && s34 == 0)`, GTA VI's own `look_pull` disabled camera look on that block; VODKA refuses to inject 1:1 deltas into it. `TickLock` tracks across multiple camera blocks in the same engine tick so an idle secondary camera never locks out the live camera, and once every block in a tick is locked, publishes `LOOK_LOCKED_BY_BLOCK = true` for immediate minigame detection.
  - **`same_tick` camera blend sharing (`mouselook.rs:302-320`):** Shares latched `(dx, dy)` across blending cameras if `dt < 1_500 || (engine_ms != 0 && engine_ms == last_ms && dt < 50_000)` (survives slow frames > 1.5 ms between two blending cameras in the same engine tick!).
- **VIctory (`crates/victory-hle/src/mousehook.rs:63-68, 147-192, 231-258` & `gameinput.rs:945-952`):**
  - Uses separate `AtomicI32` pairs (`CAM_DX`/`CAM_DY` and `MOUSE_MOVED[0]`/`[1]`), susceptible to diagonal tearing under high-Hz concurrent raw mouse updates.
  - `look_returned` (`mousehook.rs:237-257`) does **not** check `[block + 0x34c]` or `[block + 0x20/+0x24/+0x30/+0x34 == 0.0]`, so 1:1 deltas can still write into disabled/locked camera blocks.
  - `BLEND_US = 1_500` (`mousehook.rs:51, 184`) checks wall-clock microseconds only, without comparing `ENGINE_TIME_MS`.
  - Note: VIctory's `mousehook.rs:58-61, 130-144` caches `RADIAL_WHEEL_CACHED` off the camera thread (good optimization to keep!).
- **Verdict:** **VODKA-BETTER — P0 (Effort S).**
- **Implementation Recipe:**
  - Replace `(CAM_DX, CAM_DY)` in `mousehook.rs` and `MOUSE_MOVED` in `gameinput.rs` with `AtomicPair(AtomicU64)` (+ VODKA's carry-leak unit test `mouselook.rs:1911-1923`).
  - Add `block_locked` check (`+0x34c`, `+0x20/+0x24`, `+0x30/+0x34`) and `TickLock` + `same_tick` latching (`ENGINE_TIME_MS` is already defined in `mousehook.rs:33`!) inside `mousehook.rs::look_returned`.

#### 3. Turn-Rate Clamp Removal (`0x87_52D4`, `LARP_TURN_LIMIT`)
- **VODKA (`vodka-main/crates/larp-game/src/hooks.rs:1240, 1967`, `vodka-main/apps/larp/src/hooks.rs:2389-2411`, `vodka-main/apps/larp/src/run.rs:282`):**
  - Build-gated (`blake3 == b99f876b...`) + exact byte-verified load-time patch at RVA **`0x87_52D4`**:
    - Expected old bytes (6 B): `&[0x0F, 0x87, 0x26, 0x03, 0x00, 0x00]` (`ja +0x326`)
    - Replacement bytes (6 B): `&[0x90; 6]` (6× `NOP`)
  - Removes the console inter-frame camera turn-rate clamp (~330 deg/s) that truncated camera motion vectors during fast mouse flicks, causing severe temporal ghosting/smearing under TAA, DLSS, FSR, XeSS, and Frame Generation.
  - Enabled by default; opt-out via `LARP_TURN_LIMIT=1` ("leaves the clamp in place").
- **VIctory:** Not present anywhere in the repository.
- **Safety Check:** **Maximum safety.** Load-time only (before title threads start), gated by full 64-char BLAKE3 hash AND exact 6-byte pre-patch verification via existing `victory_loader::patch(base + 0x87_52D4, old, new)` (`crates/victory-loader/src/lib.rs:62`). Zero runtime overhead, zero heap mutation, 0% cache impact.
- **Verdict:** **NEW — P0 (Effort S).**
- **Implementation Recipe:**
  - Add `turn_limit` entry (or `CodePatch`) to `KnownBuild` in `crates/victory-game/src/lib.rs` (`rva: 0x87_52D4`, `old: &[0x0F, 0x87, 0x26, 0x03, 0x00, 0x00]`, `new: &[0x90; 6]`).
  - Call `apply_turn_limit(&hash, image.base())` in `apps/victory/src/run.rs` right alongside `mousehook::install`, skipping only when `VICTORY_TURN_LIMIT=1` (opt-out) or hash/bytes mismatch.

---

### V5.2 — Native RAGE Actions (`native_actions.rs`) & Vehicle/Mouselook/MnK Conveniences

#### 1. How `native_actions.rs` Works & Safety Assessment
- **Source:** `vodka-main/crates/larp-hle/src/native_actions.rs` (1,671 lines, 70 KB).
- **Mechanism (NOT pure GameInput emulation — uses 1 `callhook::hook_entry` + 9 internal RAGE helper calls):**
  - Strictly gated by exact retail 1.0.2.1 BLAKE3 (`b99f876b...`, `native_actions.rs:44, 504`) AND **10 exact prologue byte checks** (`native_actions.rs:50-78, 509-531`) before placing a single hook on `INPUT_UPDATE` (`0x0223_2ff0`, prologue `[0x56, 0x57, 0x48, 0x83, 0xec, 0x48]`):
    - `SUBSCRIBE` (`0x041c_9310`), `LOCK_FN` (`0x0000_4b40`), `UNLOCK_FN` (`0x04d9_dab0`), `GAME_ALLOC` (`0x04d9_c140`), `MAP_FIND_INSERT` (`0x0509_1ff0`), `LIST_APPEND` (`0x001d_69d0`), `MAPPING_CTOR` (`0x0140_5630`), `MAPPING_SET_ACTIVE` (`0x001d_6990`), `KBM_SET_SOURCE` (`0x00a7_5a50`).
  - Runs on the title's own input-update thread and wraps all control-table inspection and patching inside the engine's own `LOCK_FN(base + SYSTEM_LOCK)` / `UNLOCK_FN(base + SYSTEM_LOCK)` (`0x0ab7_7b98`, `native_actions.rs:572-603`).
  - **Two cleanly separable layers inside `native_actions.rs`:**
    1. **Layer 1 — Read-Only 0 ms Minigame & Radio Detection (`native_actions.rs:648-880`):**
       - Reads `CONTROLS_COUNT` (`0x0ab7_7bd4`) and `SOURCES_CAP` (`0x0ab7_7e80`) under `SYSTEM_LOCK` without modifying a single byte of game memory.
       - Checks active mappings (`[m + 0x41] == 1`) under `RIGHT_X` (`0x3012`) / `RIGHT_Y` (`0x3013`) AND verifies the per-control resolved enabled bit `[control + 0x158] & 0x02 != 0` (`control_enabled`, catching `DISABLE_CONTROL_ACTION`!).
       - Matches against 50+ known `MINIGAME_RIGHT_STICK_HASHES` (lockpicking, slimjim, hotwiring, safe cracking, fishing reel, rotate right stick, **plus van slim-jim door break-in `0x8ca2_e22a` / `0xbba2_a415`** which leaves `INPUT_LOOK_*_ONLY` enabled!).
       - Fallback: if **no** `CAMERA_LOOK_RIGHT_STICK_HASHES` control is enabled while another right-stick control is enabled, returns `StickContext::Radio` if hash `0x69cf_4b1f` (suppressed in vehicles so mouse doesn't hold a stick angle and continuously cycle radio stations, `native_actions.rs:479-491`) or `StickContext::Minigame` otherwise!
       - **Safety:** Very high (pure read-only under engine lock, pointer-checked, tested against synthetic arenas in `native_actions.rs:1534-1670`).
    2. **Layer 2 — Surgical Native Action Injection (`native_actions.rs:882-1478`, opt-in/toggleable via `NativeActions`):**
       - Calls `SUBSCRIBE(0)` once a pad (`1..0x20`) appears in `SUB_SLOTS` (`0x0ab7_a0c0`), subscribing RAGE's control system to KBM device `0` (`KBM_DEVICE = 0x09ab_1bc0`).
       - Pre-registers 9 synthetic non-overlapping KBM source IDs (`BUTTON_SRC_BASE = 0x1020..=0x1028`, `COMBO_SRC_BASE = 0x2200..=0x2208`) via `MAP_FIND_INSERT` so the source map never reallocates mid-walk.
       - Clones mapping source sets (and `states` array for `CLASS_PLAIN = 0x065b_4c80`; or fills `NO_SOURCE` secondary slot for `CLASS_STEPS = 0x065b_4e00` / `CLASS_THRESHOLD = 0x065b_4f20`) using `GAME_ALLOC`, updates pointers with `Release` fences, mirrors active listings via `LIST_APPEND`, and creates 2 PC-only mappings (`INPUT_NEXT_WEAPON` `0xfd0f_0c2c`, `INPUT_PREV_WEAPON` `0xcc10_75a7`) via `MAPPING_CTOR` synced to `INPUT_JUMP` (`0xd9d0_e1c0`).
       - Feeds `KBM_SET_SOURCE` **only on state transitions** (`native_actions.rs:1458-1477`), wiring:
         - `WheelDown`/`WheelUp` on foot → `INPUT_NEXT_WEAPON` / `INPUT_PREV_WEAPON` (`WheelPulse` 100 ms hold + 60 ms release gap; reverses clear opposite backlog; completely silent on Map/Menus/F6 unlock).
         - `WheelDown`/`WheelUp` in Weapon Wheel → `INPUT_HUD_QUICK_SELECT_NEXT_ITEM` / `PREV_ITEM`.
         - `H` → `INPUT_VEH_HEADLIGHT_NEXT` (headlights without ducking!).
         - `G` → `INPUT_QUICK_THROW_AIM`, `INPUT_DETONATE`, `INPUT_SCOPED_DETONATE`.
         - `X` → `INPUT_SWITCH_SHOULDER` (with `eval_pad` suppressing Xbox `X` jump while aiming on foot!).
         - `Ctrl` → `INPUT_DIVE` (underwater dive).
         - `RMB` → `INPUT_VEH_CAR_AIM`, `INPUT_VEH_BOAT_AIM` (drive-by aim without braking or strobing LB Weapon Wheel!).
       - **Safety:** Well-engineered & verified (10 prologue checks, engine lock, `catch_unwind`, `st.patched` deduplication so recycled heap addresses re-patch cleanly without double-patching, intentional tiny one-time leak of original ~10 mapping source sets on game heap so no stale pointers ever dangle). Still touches live RAGE heap structures → **recommend exposing as opt-in/toggleable (`VICTORY_NATIVE_ACTIONS=1`, with Layer 1 read-only minigame detection enabled whenever MnK direct camera is active)**.

#### 2. `vehicle.rs` Line-by-Line Comparison
- **What VIctory already has (`crates/victory-hle/src/vehicle.rs:1-894`):**
  - `AutoCenterMode::{On, Auto, Off}` (`1.5 s` free-look hold in `Auto`), `F8` live cycle (`lifecycle.rs:591-595`), `note_mouse_motion()`.
  - `is_cinematic_camera_active()` reading `CAM_DOMINANT_DIRECTOR` / `CAM_GAMEPLAY_DIRECTOR` / `CAM_CINEMATIC_DIRECTOR` / `CAM_CINEMATIC_ALT_DIRECTOR`.
  - **VIctory-Exclusive (KEEP!):** `equipped_weapon_hash()` & `is_unarmed()` (`PED_COMP_WEAPON = 0x4b`, `PED_WEAPON_HASH_OFF = 0x1714`, `WEAPON_UNARMED_HASH = 0xa271_9263`, `vehicle.rs:77-79, 705-747`), powering `VICTORY_LMB_MELEE=1` and `VICTORY_ADS_SENS`. VODKA lacks this!
- **What VODKA adds (`vodka-main/crates/larp-hle/src/vehicle.rs:58-81, 122-130, 376-434, 488-502, 668-735`):**
  1. **`Seat::BoatDriver`** (`VEH_TYPE_BOAT_MASK = 0x0e00`, `eVehicleType` 9..=11): separates watercraft from cars so `Space` stays Xbox `X` (boat-to-boat jump) instead of handbrake!
  2. **Wheelchair detection (`is_wheelchair_veh`)**: reads vehicle ECS component `0x0d` (`VEH_COMP_STRIDE=0x0abb_dfe4`, `VEH_COMP_MAP=0x0abb_dff0`, `VEH_COMP_POOLS=0x0abb_e000`, `VEH_TAGS_BITSET_OFF=0x680`) and looks up `VEH_TAG_WHEELCHAIR = 0xb9c8_d333` in `VEH_TAG_MGR` (`0x0856_6280`). Reports `Seat::Passenger` so driving remaps stay off and on-foot LT/RT aim/shoot keep working!
  3. **`is_true_cinematic_camera_active()` (`vehicle.rs:490-502`)**: checks only `CAM_CINEMATIC_DIRECTOR` / `CAM_CINEMATIC_ALT_DIRECTOR` (excluding scripted minigame directors where `dominant != gameplay`).
  4. **`map_active()` guard in `in_play()` (`vehicle.rs:377`)**: VIctory's `vehicle.rs:20` explicitly noted `Not ported: ... the map check in in_play`, even though VIctory now has `crate::mapmouse::is_map_active()`! Adding `if crate::mapmouse::is_map_active() { return false; }` fixes vehicle remaps leaking while the world map is open.

#### 3. Complete Convenience Matrix (`vodka mnk.rs` vs `victory gameinput.rs` + `lifecycle.rs`)

| Convenience Feature | VIctory Today | VODKA (`mnk.rs` / `native_actions.rs`) | Action |
|---|---|---|---|
| Scroll-wheel weapon switch (on foot + Weapon Wheel, Map/Menus intact) | D-pad Left/Right pulse only (`gameinput.rs:1171-1178`) | Native `INPUT_NEXT/PREV_WEAPON` & `HUD_QUICK_SELECT_NEXT/PREV_ITEM` (`WheelPulse` 100/60 ms) | **Port (V5.2b)** |
| `H` headlights without ducking | Missing (must hold D-Pad / collides) | Native `INPUT_VEH_HEADLIGHT_NEXT` | **Port (V5.2b)** |
| `G` quick-throw / detonate explosives | Missing | Native `INPUT_QUICK_THROW_AIM` / `DETONATE` / `SCOPED_DETONATE` | **Port (V5.2b)** |
| `X` swap shoulder while aiming (no jump) | Missing | Native `INPUT_SWITCH_SHOULDER` + suppress Xbox `X` while aiming on foot (`mnk.rs:1482-1504`) | **Port (V5.2b)** |
| `Ctrl` underwater dive | Missing | Native `INPUT_DIVE` | **Port (V5.2b)** |
| `RMB` car/boat drive-by aim without braking or Weapon Wheel | **Bug:** `gameinput.rs:1145-1147` maps `RMB`→`LEFT_SHOULDER` (opens Weapon Wheel!) | Suppresses `LT`/`LB` on `RMB` while driving; native `INPUT_VEH_CAR/BOAT_AIM` + LMB→RB gated by `!radial_wheel` | **Port (V5.2b/d)** |
| Horn (`Ctrl`/`Shift`→`LS`) while driving | **Bug:** `gameinput.rs:1108` suppresses ALL buttons on lean keys (breaks `Ctrl` horn!) | `bit != LEFT_STICK` exemption (`mnk.rs:1499`) keeps `Ctrl` horn working while `Shift` leans without `A` | **Fix immediately (V5.2d)** |
| 0 ms minigame right-stick + van slim-jim without `Alt` + radio fix | Manual `left_stick_drag`/`right_stick_drag` key only (`gameinput.rs:1205-1230`) | 0 ms `StickContext::{Minigame, Radio}` + `LOOK_LOCKED_BY_BLOCK` + automatic positional 360° stick + `IJKL` 1.5 s grace | **Port (V5.2a/d)** |
| Weapon Wheel positional 360° stick | Velocity `mouse_stick` (snaps to center on stop) | Positional `pos_stick` (`pos_mode = 1`), holds exact slice steady | **Port (V5.2d)** |
| `Space` car handbrake / boat jump / Cinematic Auto Drive / Quick Nav (`Hold Down`) | No handbrake remap, no `BoatDriver`, no `quick_nav_held`, no Cinematic `W/S→left_y` fallback | `Seat::Driver`→`A`, `BoatDriver`→`X`, Cinematic→`X`, `Hold Down` yields `Space`/`Q` cleanly | **Port (V5.2c/d)** |
| Aircraft (`Q`/`E` yaw, `Space` fire) | Customizable `flight_*` + **`flight_mouse`** (all unbound by default!) | Default `Q`/`E`→`X`/`B` yaw + `Space`→`RB` fallback + `Hold Down` yield | **Merge:** keep VIctory's `flight_*` & `flight_mouse`, add sensible defaults + `Hold Down` yield |
| Wheelchair detection | Missing (applies driving remaps!) | ECS tag `0xb9c8_d333` → `Seat::Passenger` | **Port (V5.2c)** |
| 1-button `Focus` (`CapsLock`/`Mouse4` → `LS|RS`) | Missing | `mnk.rs:1522-1524` | **Port (V5.2d)** |
| Diagonal WASD unit-circle normalization | Missing (`W+D` = `(1.0, 1.0)`, radius 1.414) | `normalize_unit_circle` (`mnk.rs:1432-1435`) | **Port (V5.2d)** |
| Mouse button latching + `WM_MOUSEACTIVATE` focus-click swallow + menu-exit swallow | `GetAsyncKeyState` polling only (clicking back into window shoots/confirms!) | `LATCHED` + `ACTIVATING`/`FOCUS_CLICK` + `SWALLOWED` (`mnk.rs:66-110, 1893-1953`) | **Port (V5.2d)** |
| `VehicleAutoCenter = auto` (1.5 s) + `F8` live cycle | **Already in VIctory** (`vehicle.rs:100-199`, `lifecycle.rs:591-595`) | Same (default `auto` vs VIctory default `on`) | **EQUIVALENT** |
| Live `[`/`]` `AimSensitivity`, `F5` Force On-Foot, `F6` Cursor Lock | Missing | `mnk.rs:2077-2104` (`F5`, `F6`, `[`/`]` ±15%) | **Port (V5.2d)** |
| `VICTORY_LMB_MELEE`, `VICTORY_ADS_SENS`, `walk`/`walk_scale`, `flight_mouse`, `curve`/`full_at`, `taps.rs`, `padtape` | **Already in VIctory** | **Not in VODKA** | **KEEP (OURS-BETTER)** |

---

### V5.3 — Hot-Reloading Controls, `HIDE_PAD_CURSOR`, First-Menu Fix, First-Person (`F7`), Keyboard Polling (`#2151`) & `menumouse.rs`

#### 1. Live `bindings.ini` Hot-Reload vs VIctory's `VICTORY_CONTROLS_FILE`
- **VIctory (`crates/victory-hle/src/modules/gameinput.rs:582-847`):**
  - Already supports live hot-reloading from `VICTORY_CONTROLS_FILE` every 500 ms (`mtime` check, driven by the Win32 launcher's Controls tab!).
  - **Weaknesses compared to VODKA (`vodka-main/crates/larp-hle/src/modules/gameinput/mnk.rs:379-429, 659-1061`):**
    1. Locks `static READ: Mutex<Read>` and clones `Controls` on **every 8 ms poll** (`gameinput.rs:824-846, 1605`); VODKA uses a thread-local `Arc<Bindings>` cache keyed by `CONFIG_REV: AtomicU64` (zero lock, zero alloc on the poll thread!).
    2. Uses hex virtual keys only (`a 0D 20`) instead of human-readable key names (`A = Shift, Enter`, `RT = Mouse1`), and checks filesystem `mtime` (can read half-written external edits or miss rapid same-second saves); VODKA's dedicated `bindings-watch` thread (`mnk.rs:1008-1061`) uses `BindingWatch` (two identical reads 300 ms apart) + validation before publishing, keeping previous bindings on parse errors.
    3. `mousehook` and `vehicle` don't receive live pushed updates from controls reloads (e.g., `invert_y`, `sensitivity`, `keyboard_driving`, `auto_center`).
- **Verdict:** **COMPLEMENTARY — P2 (Effort M).**
- **Implementation Recipe:** Keep 100% backward compatibility with `VICTORY_CONTROLS_FILE` (used by `apps/victory-launcher`), while upgrading `Controls` storage to `Arc<Controls>` + `CONFIG_REV` thread-local snapshot, adding VODKA's human-readable key-name parser alongside hex VKs (so both `a 20` and `A = Space, Shift` parse cleanly), and optionally watching a companion `bindings.ini` with `BindingWatch` two-read debouncing.

#### 2. `LARP_HIDE_PAD_CURSOR`
- **VODKA (`vodka-main/crates/larp-hle/src/modules/gameinput/mnk.rs:1955-2022`):**
  - Opt-in (`LARP_HIDE_PAD_CURSOR=1`). On rising-edge gamepad activity (`!PAD_HELD.swap(pad) && pad`, avoiding fighting mouse movement when a stick is held), checks that our window is foreground and the cursor is inside the client area, sets `PAD_CURSOR_HIDDEN = true`, and posts `WM_SETCURSOR(hwnd, HTCLIENT)` (`lparam = HTCLIENT`, high word = 0).
  - In `window_message` (`mnk.rs:2007-2022`): synthetic `WM_SETCURSOR` (`lparam == HTCLIENT`, high word 0) calls `SetCursor(NULL)` and returns `1`; any real mouse-generated `WM_SETCURSOR` (non-zero high word = `WM_MOUSEMOVE`/etc.), keyboard press, `WM_KILLFOCUS`, or F6 unlock clears `PAD_CURSOR_HIDDEN` and immediately restores the cursor.
- **VIctory:** Currently only hides cursor in `lifecycle.rs:569-577` when `mouse_look_active()` is true; controller-only players have a permanent visible Windows arrow over the game!
- **Verdict:** **NEW — P2 (Effort S).** (~60 lines in `lifecycle.rs` + `gameinput.rs`, opt-in `VICTORY_HIDE_PAD_CURSOR=1` or exposed in launcher.)

#### 3. First-Menu Input Fix (`#756`/`#781`)
- **VODKA (`vodka-main/crates/larp-gpu/src/pipeline.rs:1188-1215`, `apps/larp/src/hooks.rs:1147`):**
  - VODKA previously gated all input during startup pipeline compilation via `holding_input() -> bool`; `#756`/`#781` added `PHASE_WAIT_INSTALLED` (`render_phase_wait_installed()`) so `holding_input()` returns `false` on builds with a verified render-phase loading barrier.
- **VIctory:** Grep confirms VIctory does **not** have `holding_input()` anywhere — input in the first menu is never blocked during compilation.
- **Verdict:** **SKIP** (N/A unless VIctory introduces startup input gating later).

#### 4. First-Person View (`F7`)
- **VIctory (`crates/victory-hle/src/firstperson.rs:1-167`, `lifecycle.rs:587-589`):** Already ported! Hooks `SELECT = 0x0083_17a0` (prologue `[0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53]`), reads `VIEW_STATE = 0x0507_3c20` + `0x98`, toggles via `F7`.
- **Difference:** VIctory skips installing the hook unless `VICTORY_FIRST_PERSON=1` (`firstperson.rs:114`), so pressing `F7` does nothing unless you launch directly into first-person. VODKA installs the hook unconditionally (starting with `ON = false` unless `LARP_FIRST_PERSON=1`) so `F7` works on demand anytime.
- **Verdict:** **EQUIVALENT — P3 (Effort S)** (optionally support `VICTORY_FIRST_PERSON=standby` or install with `ON=false` when unset, per launcher preference).

#### 5. Zero-Alloc Keyboard Polling (`#2151`) & Non-Blocking XInput Poll/Rumble
- **Keyboard Polling Comparison:**
  - **VIctory (`crates/victory-hle/src/modules/gameinput.rs:2723-2983`):** Uses an **event-driven Raw Input keyboard window** (`HWND_MESSAGE` + `RIDEV_INPUTSINK` + `WM_INPUT`), only calling `GetAsyncKeyState` on currently-held keys and sweeping all keys once every 32 polls (256 ms). Saves ~0.4 CPU cores vs VODKA's 240 `GetAsyncKeyState` calls every 8 ms (`vodka-main/crates/larp-hle/src/modules/gameinput.rs:1726-1767`)! **VIctory is strictly better here.**
  - **Two small wins to port from VODKA (`vodka gameinput.rs:1754-1793`):**
    1. **`extended_scan_code(vk, raw_scan)` (`gameinput.rs:1783-1793`):** Ensures `| 0xE000` is set for arrow/nav/numpad-divide/Win/Apps/RCtrl/RAlt keys (`0x21..=0x28 | 0x2D | 0x2E | 0x5B..=0x5D | 0x6F | 0xA3 | 0xA5`). VIctory (`gameinput.rs:2467`) passes raw `MapVirtualKeyW(..., MAPVK_VK_TO_VSC_EX)` without guaranteeing `0xE000`.
    2. Eliminate the intermediate `Vec<u8>` in `Host::keys()` (`gameinput.rs:2457-2474`) by writing directly into a reusable/single `Vec<KeyState>`.
- **Bonus HLE Perf Discovery — Non-Blocking XInput Empty-Slot & Rumble Threads (`vodka gameinput.rs:782-809, 1422-1430, 1599-1681`):**
  - In VIctory (`gameinput.rs:2424-2434, 2153-2163`), `XInputGetState` on empty slots runs **synchronously on the 8 ms poll thread** every 1 s (up to 67 ms stall!) and `XInputSetState` runs **synchronously inside the title's `set_rumble` call under `hub.source` mutex**!
  - VODKA offloads empty-slot probing to `"gameinput: empty slots"` (`CONNECTED: [AtomicBool; 4]`) and offloads `set_rumble` to `"gameinput: rumble"` via a lock-free `AtomicU64` (`RUMBLE_SET | low << 16 | high`), making `set_rumble` O(1) non-blocking!
- **Verdict:** **OURS-BETTER** (keyboard raw input) / **VODKA-BETTER** (`extended_scan_code` + async XInput threads) — **P1 (Effort S)**.

#### 6. `menumouse.rs` & Menu Hover-to-Select (`fwui` Hooks)
- **VIctory (`crates/victory-hle/src/mapmouse.rs:1-1558`):**
  - Hooks the **world map only** (`MapInputHandler` + `MapCam`), plus PlayStation capacitive touchpad pan/pinch-zoom (`on_touchpad_drag`/`on_touchpad_zoom`, `mapmouse.rs:989-1015` — **VIctory-exclusive, KEEP!**).
  - **Missing from VIctory:**
    1. **Pause / Frontend / Settings / Shop Menu Hover-to-Select & Clicks (`vodka mouselook.rs:998-1017, 1419-1788` + `menumouse.rs:1-456`):**
       - Hooks `UI_SCREENS_LOOP` (`0x022b_f310`, prologue `[0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20]`) after verifying all 9 `FWUI_*` prologues (`FWUI_GET_BOUNDS` `0x0108_abf0`, `FWUI_IS_FOCUSABLE_1` `0x0232_f250`, `FWUI_IS_FOCUSABLE_2` `0x02a2_95f0`, `FWUI_DYN_LIST_WIDGET` `0x008e_84e0`, `FWUI_LIST_ITEM_ID0` `0x02a2_bc50`, `FWUI_CTRL_PROCESS_FOCUS` `0x0232_e580`, `FWUI_CTRL_SET_TARGET` `0x0232_f300`, `FWUI_MGR_PROCESS_FOCUS` `0x02a2_8670`, `FWUI_MGR_SET_TARGET` `0x02a2_8820`).
       - Includes VODKA's two critical UX fixes: **`ROW_HIGHLIGHT_VTABLE = 0x061a_0f90`** (`mouselook.rs:1474-1552`, skips non-selectable Settings group headers/separators so hovering them doesn't snap selection back to item 0!) and **`rect_inside(bounds, clip)`** (`mouselook.rs:1482-1487`, 2 px slack preventing partially scrolled list rows from oscillating auto-scroll under a still cursor!).
       - Menu clicks/scroll (`menumouse.rs`): LMB = A, RMB = B, Wheel = D-Pad Up/Down (70 ms pulse / 40 ms gap), XButton1/2 = LB/RB; plus `menu_or_paused()` checking `EXTRA_PAUSE` (`0x0745_3ed0`) and `UI_MODAL_MGR` (`0x09e2_4df8` `+0x14 != 0`) so cursor unlocks on modals too!
    2. **Gamepad-Safe Map Cursor Coexistence (`menumouse.rs:38, 104-114, 185-201, 270-279`):**
       - `MAP_CURSOR_ACTIVATE_SQ = 4` ignores stationary/synthetic `WM_MOUSEMOVE` when a gamepad user opens the map (VIctory `mapmouse.rs:1075` sets `CURSOR_ACTIVE = true` on any `WM_MOUSEMOVE`!).
       - `on_pad_activity()` immediately yields the map cursor back to the gamepad when host pad input arrives!
- **Verdict:** **COMPLEMENTARY — P1 (Effort M).**
- **Implementation Recipe:** Port `menumouse` + `UI_SCREENS_LOOP`/`FWUI_*` hooks (gated by `VICTORY_MENU_MOUSE=1` or extending `VICTORY_MAP_MOUSE=full`), add `MAP_CURSOR_ACTIVATE_SQ = 4` and `on_pad_activity()` to `mapmouse.rs`, and preserve VIctory's `on_touchpad_drag` / `on_touchpad_zoom` and `VICTORY_MAP_MOUSE=wheel` mode.

---

### V5.4 — Live Prompts (`prompts*`) & DualSense (`hid.rs`, `playstation.rs`, `haptics.rs`, `touchpad.rs`, `ps5_trigger.rs`, `sdl.rs`)

#### 1. Prompts Comparison (`vodka-main/crates/larp-game/src/prompts*` vs `crates/victory-game/src/prompts*`)

| Component | VIctory (`crates/victory-game/src/prompts*`) | VODKA (`vodka-main/crates/larp-game/src/prompts*`) | Diff Summary |
|---|---|---|---|
| `prompts/font.rs` | 12.8 KB | 12.8 KB | **EQUIVALENT** (only crate-name/formatting diffs) |
| `prompts/playstation.rs` | 58.5 KB | 58.5 KB | **EQUIVALENT** (only crate-name/formatting diffs) |
| `prompts.rs` | 46.1 KB | 54.0 KB | VODKA adds **`right_stick_mouse_labels`** (`prompts.rs:255-276`: unbound right-stick icons in KBM mode become `Mouse` / `M↑` / `M↓` / `M←` / `M→` instead of Xbox `(R)`) + **`with_alternates` & `live_classes`** (`prompts.rs:308-553`: embeds Xbox + KeyCaps + PlayStation sprites + ActionScript `LiveIcon` bytecode into every served icon movie!) |
| `prompts/hook.rs` | 23.6 KB | 41.4 KB | **HUGE GAP:** VIctory stores a single `static STYLE: OnceLock<Style>` (`hook.rs:52`) picked once at startup! VODKA replaces it with `Choice { styles, pick }` + **`class_lookup` detour** on `ApplicationDomain.getDefinition` (RVA **`0x58f_2b90`**, entry bytes **`[0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x60]`**, `larp-game/src/lib.rs:43-45`), redirecting `platform_xbsx.input_icons.Main_Button_<N>` → `platform_live.input_icons.Main_Button_<N>` and answering `larp_look.Current` with `larp_look.L0` (Xbox) / `L1` (KeyCaps) / `L2` (PlayStation) every frame, with safe `holds_object(out)` fallback! |
| `crates/*-formats/src/{abc.rs,gfx.rs}` | `abc.rs` **missing**; `gfx.rs` 35.6 KB | `abc.rs` **16.2 KB**; `gfx.rs` 40.3 KB (+126/-18 lines) | `abc.rs` synthesizes valid Scaleform/AVM2 `DoABC` tags; `gfx.rs::with_sprite_copies` clones icon sprites under alternate class prefixes (`platform_xbox`, `platform_keys`, `platform_ps5x`) |
| Live Device Tracking (`LastInput`) | **Missing** | `gameinput.rs:135-165, 223-230, 842-857, 927-929`; `mouselook.rs:810` | Tracks `LastInput::{KeyboardMouse, Pad, PlayStationPad}` with **stick-drift guard (`PadState::pressed()` > `0.25`)** and **desk-bump mouse guard (`|dx| + |dy| >= 4` raw counts)** |

- **Verdict:**
  - **V5.4a (True Live Auto-Switching Prompts):** **VODKA-BETTER — P0 (Effort M).**
  - **V5.4b (`(R)` → `Mouse` / `M↑↓←→` KBM Prompts):** **NEW — P1 (Effort S).**
- **Safety Check:** `class_lookup` (`0x58f_2b90`) has 7 position-independent prologue bytes (`push rsi; push rdi; push rbx; sub rsp, 0x60`) verified before `victory_loader::detour(...)` (`crates/victory-loader/src/lib.rs:62`) installs; if the detour ever fails, VODKA degrades cleanly to switching on next icon-movie load. Also keep VIctory's `PromptsAsked` opt-in default (`VICTORY_PROMPTS` unset = untouched stock Xbox).
- **Implementation Recipe:**
  1. Port `vodka-main/crates/larp-formats/src/abc.rs` → `crates/victory-formats/src/abc.rs` and the 126-line `SpriteCopy` / `with_sprite_copies` diff → `crates/victory-formats/src/gfx.rs`.
  2. Add `class_lookup: CodeOffset(0x58f_2b90)` & `class_lookup_entry: &[0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x60]` to `HookOffsets` in `crates/victory-game/src/{prompts.rs, lib.rs}`.
  3. Port `right_stick_mouse_labels`, `with_alternates`, `live_classes` into `crates/victory-game/src/prompts.rs` and `Choice` / `class_lookup` detour into `crates/victory-game/src/prompts/hook.rs`.
  4. Add `LastInput` + `PadState::pressed()` (`> 0.25`) + raw-mouse `>= 4`-count threshold into `crates/victory-hle/src/modules/gameinput.rs` & `mousehook.rs`/`lifecycle.rs`, and wire `apps/victory/src/run/prompts.rs` so `VICTORY_PROMPTS=auto` draws `[Style::KeyCaps, Style::PlayStation]` + stock Xbox and switches live via `gameinput::last_input()`!
  5. Note: When `VICTORY_CONTROLS_FILE` has default `look_up`/`down`/`left`/`right` (`I/K/J/L`), omit `RightStick*` from `parse_bound_keys` (`apps/victory/src/run/prompts.rs:38-41`, matching `vodka mnk.rs:1113-1114`) when mouse look is on so `(R)` prompts show `Mouse` / `M↑↓←→` instead of `I`/`J`/`K`/`L`!

#### 2. DualSense / PlayStation Controller Comparison
- **Why the file sizes look different (`playstation.rs` 111 KB vs 56 KB):**
  - VODKA puts HID enumeration, reader threads, `parse`, `output_report`, and the `0x65F1CF0` `.data` vtable hook all into one monolithic `playstation.rs` (111.3 KB) + small `ps5_trigger.rs` (13.6 KB) = **124.9 KB**.
  - VIctory cleanly separated them into `hid.rs` (52.6 KB) + `playstation.rs` (56.5 KB) + `ps5_trigger.rs` (29.7 KB, holding `install_hook`/`apply_hook` + tests) = **138.8 KB**.
  - `haptics.rs` (38.9 KB vs 38.1 KB), `touchpad.rs` (37.9 KB vs 34.2 KB), `ps5_rumble.rs` (9.3 KB vs 5.5 KB), and `vehicle_notch.rs` (18.2 KB vs 12.5 KB) are **functionally identical at the core** — VIctory's versions are actually **better guarded and better tested**!

- **Where VIctory is ALREADY BETTER (`OURS-BETTER` — MUST PRESERVE):**
  1. **5-LED DualSense Player Indicator Bar** (`VICTORY_DS_PLAYER_LEDS=auto|on|1|p1..p4|0xXX` + `set_live_player_leds`, `crates/victory-hle/src/modules/gameinput/playstation.rs:260-356`). Absent in VODKA.
  2. **DualSense Bluetooth `0x31` Sequence Counter** (`r[1] = (seq & 0x0F) << 4`, incrementing mod 16 in `hid.rs:900` & `playstation.rs:892`). VODKA hardcodes `r[1] = 0x00` (`vodka playstation.rs:963`).
  3. **Touchpad World-Map 1-Finger Pan & 2-Finger Pinch-Zoom** (`hid.rs:986-991` → `mapmouse::on_touchpad_drag/zoom`). VODKA explicitly dropped it (`vodka playstation.rs:1863-1866`: `let _ = (out.map_pan, out.map_zoom);`).
  4. **Bluetooth Input Report CRC-32 Verification** (`hid.rs:150-154, 163-167`, `0xA1` seed on DS4 `0x11` & DualSense `0x31`). VODKA does not validate input CRCs.
  5. **Stricter Code-Patch Safety:** `haptics.rs` verifies `build_matches` AND calls `FlushInstructionCache` on trampoline + patched site (`haptics.rs:490, 522`); `ps5_trigger.rs`, `ps5_rumble.rs`, and `vehicle_notch.rs` verify build hashes and include live executable-page unit tests.
  6. **Zero `SDL3.dll` dependency** for USB + Bluetooth DualSense/DualSense Edge/DS4.

- **6 Genuine Bugs / Gaps in VIctory That VODKA Fixes (HIGH-VALUE CHERRY-PICKS):**
  1. **[P0 BUG] `DeviceInfo::rumble_motors` reports `0x3` instead of `0xF` (`crates/victory-hle/src/modules/gameinput.rs:1400`):**
     - VODKA (`vodka gameinput.rs:574-581`, citing `#1525`) sets `rumble_motors: if playstation::hooks_enabled() { 0xF } else { 0x3 }` (bits 0..3 = low, high, left trigger, right trigger).
     - VIctory hardcodes `0x3`, which prevents the title from sending `SetRumble` trigger motor levels (`params[2]`, `params[3]`) to DualSense's trigger-rumble fallback! **1-line fix** (`if playstation::triggers_hooks_enabled() { 0xF } else { 0x3 }`).
  2. **[P0 BUG] USB + Bluetooth Twin Deduplication by MAC Address (`vodka playstation.rs:873-899, 1256, 1500-1519, 1564-1652`):**
     - When a DualSense/DS4 is paired over Bluetooth AND plugged in via USB (e.g., to charge or use USB PadHaptics), Windows lists BOTH HID interfaces. VIctory (`hid.rs:563`) deduplicates by device path only, opening **two readers for one controller** (double inputs + conflicting trigger/lightbar/rumble writes!).
     - Port VODKA's MAC readout (feature `0x09` DualSense / `0x12` DS4 USB / `HidD_GetSerialNumberString` DS4 BT) and `TWINS` table into `hid.rs` so each physical pad opens once and seamlessly falls over if one transport drops.
  3. **[P0 BUG] Asleep Bluetooth Pad Corrupts `CONNECTED_NOW` (`crates/victory-hle/src/modules/gameinput/hid.rs:739-760`):**
     - When a paired-but-asleep BT DualSense fails `request_full_reports`, VIctory logs `"reading on"`, opens it anyway, and calls `playstation::on_pad_connected()` (`CONNECTED_NOW = true`) — flipping an active Xbox controller onto the PS5 rumble curve (`ps5_rumble`) until `QUIET_MS` closes it, repeating every 1 s!
     - Port VODKA's check (`vodka playstation.rs:1608-1613, 1672-1678`): close & skip non-answering BT pads *before* registering them or setting `CONNECTED_NOW = true`.
  4. **[P1] Dedicated Background HID Scan Thread + XInput-First Remapper Coexistence (`vodka playstation.rs:1278-1286`, `vodka gameinput.rs:486-493`):**
     - VIctory runs `SetupDiGetClassDevsW` + `CreateFileW` + `HidD_GetFeature` synchronously on the 8 ms poll thread every 1 s (`hid.rs:514-581`), AND lets HID claim empty slot 1 when a remapper (DS4Windows / Steam Input) already owns XInput slot 0 (`gameinput.rs:2425-2434`), causing double input in `one_pad` mode.
     - Port VODKA's background scan thread + `use_native_hid(Mode::Auto)` check (stand aside when ANY XInput slot is occupied unless `VICTORY_HID_PADS=both`).
  5. **[P1] Unconditional Startup & Disconnect Stale Trigger Clear (`#1285`, `vodka playstation.rs:1726-1734, 1904, 1919-1941`):**
     - Initialize `sent_triggers = [0xFF; 11]` and send DualSense `effect_off` (`0x05`) unconditionally on open & disconnect even if `triggers_enabled()` is false, so stiff triggers left behind by another game or prior crash are always released.
  6. **[P2] DS4 Wireless USB Adapter (`DONGLE_PID = 0x0BA0`, `vodka playstation.rs:43, 904-906, 1841-1844`):**
     - VIctory's `playstation.rs:39, 62` already recognizes `0x0BA0`, but `hid.rs:27-35` rejects it (`None`). Add `0x0BA0 => Some(Kind::Ds4)` + `dongle_empty(report)` (`report.len() >= 64 && report[0] == 0x01 && report[31] & 0x04 != 0`).
  7. **[P3 Optional] `sdl.rs` (`vodka-main/crates/larp-hle/src/modules/gameinput/sdl.rs`, 24.5 KB):**
     - Dynamically loads `SDL3.dll` if placed beside the exe, supporting Switch Pro / 8BitDo / DirectInput gamepads while explicitly passing `SDL_JOYSTICK_HIDAPI_PS4=0`, `SDL_JOYSTICK_HIDAPI_PS5=0`, and `SDL_GAMECONTROLLER_IGNORE_DEVICES` for Sony VID/PIDs so native HID keeps full DualSense support. Optional low-priority enhancement (`P3`) since VIctory already covers XInput + Sony USB/BT natively with zero external DLLs.

---

## Recommended Implementation Order for VIctory

1. **Wave 1 (P0 Quick Wins — Small Effort, Immediate Feel & Correctness Impact, 0% Cache Impact):**
   - **V5.1c:** Add `0x87_52D4` turn-rate clamp patch (`VICTORY_TURN_LIMIT=1` opt-out) → crisp DLSS/FG motion vectors on mouse flicks.
   - **V5.1a + V5.1b:** Port dedicated `HWND_MESSAGE` raw-mouse thread + `AtomicPair` + `LookInputBlock` lock check (`TickLock`) + `same_tick` camera latching.
   - **V5.4c (P0 fixes):** Fix `DeviceInfo::rumble_motors = 0xF`, add USB+BT MAC twin dedup, fix asleep BT pad `CONNECTED_NOW` leak.
   - **V5.4a + V5.4b:** Port `abc.rs` + `gfx.rs::with_sprite_copies` + `LiveIcon` + `class_lookup` (`0x58f_2b90`) + `LastInput` (`>0.25` / `>=4` guards) + `(R)` → `Mouse`/`M↑↓←→` labels.
2. **Wave 2 (P1 Gameplay Polish & Ergonomics):**
   - **V5.2c + V5.2d + V5.3e:** Fix driving `Ctrl` horn (`bit != LEFT_STICK`), add `Seat::BoatDriver`, wheelchair check, `map_active()` in `vehicle::in_play()`, `Space` handbrake/boat-jump/Auto-Drive/Quick-Nav, `Focus` (`LS|RS`), unit-circle WASD, positional 360° stick, button latching + `WM_MOUSEACTIVATE` focus-click swallow, `F5`/`F6`/`[`/`]`, `extended_scan_code`, async XInput empty-slot & rumble threads, background HID scan + `use_native_hid`.
   - **V5.2a:** Port Layer 1 of `native_actions.rs` (read-only 0 ms minigame/radio right-stick detection, including van slim-jim).
   - **V5.3f:** Port `UI_SCREENS_LOOP` / `FWUI_*` menu hover-to-select (with `ROW_HIGHLIGHT_VTABLE` + `rect_inside`) and map `MAP_CURSOR_ACTIVATE_SQ=4` + `on_pad_activity()`.
3. **Wave 3 (P1/P2 Advanced PC Conveniences):**
   - **V5.2b:** Port Layer 2 of `native_actions.rs` (opt-in `VICTORY_NATIVE_ACTIONS=1`: scroll weapon switch, `H` headlights, `G` quick-throw/detonate, `X` shoulder swap, `Ctrl` dive, `RMB` car/boat aim).
   - **V5.3a + V5.3b:** Lock-free `Arc<Controls>` + `CONFIG_REV` + human-readable key names / `BindingWatch` debounce, and `VICTORY_HIDE_PAD_CURSOR`.
