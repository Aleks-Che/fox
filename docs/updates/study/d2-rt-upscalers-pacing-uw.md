# Domain D2 Audit: RT, Ray Reconstruction, Upscalers, Frame Pacing, Display & Ultrawide

Audited `vodka-main/` (v0.7.0) and `larp-main/` (v1.3.x) against current working tree on disk (Windows 10 22H2 / WDDM 2.7 / Agility SDK 620 / RTX 4080 Super 16 GB / Ryzen 7 7800X3D; policy-compliant, no MFG-Unlocker/DLL hijacking).

---

## Executive Priority Summary

| # | Item | Verdict | Priority | Target Files |
|---|---|---|---|---|
| 1 | `#3838` Streamline DLSS-G Real Camera Transforms (`VICTORY_SLFG_NO_CAMERA`) | **NEW (Critical Fix)** | **P0** | `crates/victory-gpu/src/{streamline.rs, streamline/plan.rs, draw.rs, rr.rs}` |
| 2 | RR `#695` (`VICTORY_RR_FRESH_FRAMES`, `gbuffer::active(n, depth)`, `complete` guard, `VIEW` frame freshness) | **UPSTREAM-BETTER** | **P1** | `crates/victory-gpu/src/{rr.rs, rr/gbuffer.rs, draw.rs}` |
| 3 | RR Discard Old Reflection Inputs on Camera Reset (`rr::reset_guides`) | **NEW** | **P1** | `crates/victory-gpu/src/{rr.rs, rr/gbuffer.rs, streamline.rs}` |
| 4 | HWRT `rt.rs` `#669` Lazy `compaction_buffer` Allocation (`OnceCell`) | **UPSTREAM-BETTER** | **P1** | `crates/victory-gpu/src/rt.rs:2359-2609` |
| 5 | HWRT `rt.rs` `Kept` Decoded Packed-Index Buffer Cache (`ALLOW_UPDATE` BLAS) | **NEW** | **P1** | `crates/victory-gpu/src/rt.rs:376-2515` |
| 6 | Frame Pacing `VICTORY_EVEN_PACING` (`frame.rs`) | **NEW** | **P1** | `crates/victory-gpu/src/frame.rs:113-320` |
| 7 | `VICTORY_FG_PACE_MADE` Event-Driven Fence Wait (`SetEventOnCompletion` + sub-1ms spin) | **UPSTREAM-BETTER** | **P1** | `crates/victory-gpu/src/streamline.rs:3049-3131` |
| 8 | Overlay >120 FPS Headline Bug (`self.minute`), `work.drawn` Clear, `REARM_GRACE=5` & `SL_PRESENTS` | **UPSTREAM-BETTER** | **P1** | `crates/victory-gpu/src/{overlay/perf.rs, streamline.rs}` |
| 9 | F9 Overlay Resize (`#936` `VICTORY_PANEL_SCALE` 75..=200% + glyph clipping fix + `live.toml`) | **NEW** | **P1** | `crates/victory-gpu/src/{overlay.rs, overlay/perf.rs}`, `crates/victory-hle/src/live.rs` |
| 10 | Ultrawide `#940` Series X Backbuffer Budget (128x128 tile padding + UI plane) | **UPSTREAM-BETTER** | **P1** | `crates/victory-ultrawide/src/patches.rs:309-393` |
| 11 | `VICTORY_REFLEX_SLEEP=0` (keep Reflex/PCL markers without CPU sleep) | **NEW** | **P2** | `crates/victory-gpu/src/reflex.rs:372-485` |
| 12 | `VICTORY_FSR_FG_VERSION` Fallback + `FSR_AUTO_EXPOSURE`/`PRE_EXPOSURE` | **NEW** | **P2** | `crates/victory-gpu/src/streamline/{fsr.rs, fsr_upscale.rs}` |
| 13 | `#933` `3440x1440` Direct Preset Auto-Enabling Ultrawide | **COMPLEMENTARY** | **P2** | `apps/victory/src/{run.rs, run/display.rs}` |
| 14 | `VICTORY_SWAP_BUFFERS=2..=4` + Borderless `HWND_TOP` (`lifecycle.rs:427`) | **COMPLEMENTARY** | **P2** | `crates/victory-gpu/src/host.rs`, `crates/victory-hle/src/modules/lifecycle.rs` |
| — | `RR_PREWARM_SR`/`DLSS_KEEP_SR`, `#502/#601/#904` 4K Indirect (`WIDEST=1<<20`), `LARP_STRETCH`, `FG_MIDFRAME`, `FRAME_WARP`, Wine `kept_whole` | **EQUIVALENT / OURS-BETTER / SKIP** | **SKIP** | N/A |

---

## Key Blueprints (D2)

1. **`#3838` Streamline DLSS-G Real Camera Transforms (P0):** Decouple `71883e40620a567a` camera capture in `draw.rs:4604, 5427-5436, 6960` so it runs whenever `rr::enabled() || streamline::fg_camera_wanted()`. Compute `clip_to_prev_clip` and `prev_clip_to_clip` in `f64` from `(cur, prev)` `FgView` snapshots (`SL_EARLIER`), pass real `camera_right/up/fwd/pos` and `reset = TRUE` on `Some<->None` transitions (`VICTORY_SLFG_NO_CAMERA=1` escape hatch).
2. **RR `#695` + `reset_guides` (P1):** Timestamp `VIEW: Mutex<Option<(View, u64)>>`, add `VICTORY_RR_FRESH_FRAMES` (`1..=4`), `gbuffer::active(targets, has_depth)`, `complete: bool` in `gbuffer::bound`, `width == 0 || height == 0` guard in `fits()`, and `rr::reset_guides(Some(frame + 1))` on `camera.reset` in `streamline.rs:1773`.
3. **HWRT `rt.rs` `#669` + `Kept` Decoded Indices (P1):** Replace eager `post_build(compactable)` with `OnceCell` checked after `flags &= !ALLOW_COMPACTION`. Cache `Arc<Kept>` decoded index buffers on `Structure.indices` for `ALLOW_UPDATE` BLASes to skip per-frame `DECODE` dispatches during `PERFORM_UPDATE`.
4. **Frame Pacing & FG Anchor Wait (P1):** Add `VICTORY_EVEN_PACING` (`LAST_BEGIN` + `sleep_then_spin`) in `frame.rs`; replace `sleep(500 us)` in `streamline.rs:3122` with Win32 `CreateEventW` + `SetEventOnCompletion` + `WaitForSingleObject` + sub-1ms `spin_loop()`.
5. **Overlay & FG Readout Accuracy + `#936` Scale (P1):** Switch `overlay/perf.rs:758` from `self.times` to `self.minute`; clear `work.drawn` on `None`; add `REARM_GRACE=5` + `SL_PRESENTS` in `streamline.rs`; add `VICTORY_PANEL_SCALE` (`75..=200%`), `scale_for()`, `fit_corner()`, `Output.panel_percent`, partial-column glyph `x1`/`y1` fix in `overlay.rs:642-643`, and `panel_scale` in `live.toml`.
6. **Ultrawide `#940` (P1):** Fix `victory-ultrawide/src/patches.rs:311, 366-370` using 128x128 tile pair math + UI plane pair + 2 MiB rounding (`5440x1440` -> `pool_x > 0x4000000`).
7. **P2:** `VICTORY_REFLEX_SLEEP`, `VICTORY_FSR_FG_VERSION` + `FSR_AUTO_EXPOSURE`/`PRE_EXPOSURE`, `3440x1440` auto-UW in `run.rs`, `VICTORY_SWAP_BUFFERS`, `HWND_TOP` borderless exact.
