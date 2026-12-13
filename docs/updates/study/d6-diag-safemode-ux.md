# Domain D6 Audit Report: Diagnostics, Crash Dumps, Safe Mode, Session Watch, Achievements/Playtime & Launcher UX

Audited `larp-main/` (v1.3.x) and `vodka-main/` (v0.7.0) against our current working tree (`crates/victory-gpu/`, `crates/victory-loader/`, `crates/victory-hle/`, `crates/victory-game/`, `apps/victory/`, `apps/victory-launcher/`). Pure Win32 Rust launcher policy respected (no Tauri/WebView2, no `MFG-Unlocker`, no `.asi` auto-injection).

---

## Summary Matrix

| # | Item | Verdict | Priority | Key Target Files |
|---|------|---------|----------|------------------|
| 1 | Long-Session VRAM / GPU-Wait Watchdog (`sessionwatch.rs`) | **NEW** | **P1** | `crates/victory-gpu/src/sessionwatch.rs`, `host.rs:15621`, `shadow.rs:3526` |
| 2 | Automatic Minidump Writer (`crash_dump.rs`) | **NEW** | **P0** | `crates/victory-loader/src/crash_dump.rs`, `crash.rs:55,529`, `apps/victory-launcher/` |
| 3a | `#894` Safe C++ Exception Read & Broken-Pipe Crash Guard | **UPSTREAM-BETTER** | **P0** | `crates/victory-loader/src/crash.rs:55-76,541-696` |
| 3b | `#927` `packs.rpf` Failure -> Verify Game Files Hint | **UPSTREAM-BETTER** | **P1** | `apps/victory-launcher/src/crash_diag.rs:349-377` |
| 3c | `#315` Copy Time & Volume in `VICTORY_HITCH_MS` Reports | **UPSTREAM-BETTER** | **P1** | `crates/victory-gpu/src/host.rs:15520-15592` |
| 3d | `#906` Accept Both `nv-profile` and `nvprofile` CLI | **UPSTREAM-BETTER** | **P2** | `apps/victory/src/main.rs:214` |
| 3e | `#931` Reflection Quality Restart-Only Guard | **SKIP** (N/A now; keep invariant) | **SKIP** | `crates/victory-game/src/settings.rs`, `apps/victory-launcher/src/live.rs` |
| 3f | Safe Mode (`safe_mode.rs`, `--safe`, `--safe-strict`, marker) | **NEW** | **P1** | `apps/victory/src/safe_mode.rs`, `main.rs:152`, `run.rs:605`, `victory-hle/lifecycle.rs`, launcher |
| 3g-1 | `tdr` CLI Subcommand + Removal Hint (`tdr_cmd.rs`) | **COMPLEMENTARY** | **P1** | `crates/victory-gpu/src/tdr.rs:88`, `apps/victory/src/tdr_cmd.rs`, `main.rs`, launcher Tab 3 |
| 3g-2 | `startup-report` Offline Log Analyzer (`startup_report.rs`) | **NEW** | **P2** | `apps/victory/src/startup_report.rs`, `main.rs` |
| 3g-3 | `recommend` CLI Subcommand (`recommend.rs`) | **COMPLEMENTARY** | **SKIP** | Overlaps `pc_check.rs` + `advisor.rs`; coupled to F10 `settings.ini` |
| 3g-4 | `ziplogs` Extra Files (`bindings.ini`, `live.toml`, pipeline notes) | **COMPLEMENTARY** | **P2** | `apps/victory/src/ziplogs.rs:420-550` |
| 4 | Offline Achievements & Playtime (`achievements.rs`, `playtime.rs`) | **NEW** | **P2** | `crates/victory-hle/src/{achievements,playtime}.rs`, `xuser.rs:218`, `runtime.rs:125`, `run.rs:642`, launcher |
| 5a | `#886` Save Import Container Validation & Newest-Readable Rank | **UPSTREAM-BETTER** | **P1** | `apps/victory-launcher/src/save_import.rs:89-280` (sharing `xgamesave/layout.rs`) |
| 5b | `#933` `3440x1440` Preset Auto-Enabling `VICTORY_ULTRAWIDE` | **UPSTREAM-BETTER** | **P1** | `apps/victory-launcher/src/config.rs:2893,3089`, `ui.rs:1720` |
| 5c | `#936` F9 Overlay Scale Selector (`75%..200%`) | **NEW** | **P2** | `crates/victory-gpu/src/overlay.rs:164-238`, `apps/victory-launcher/` Tab 7 + `live.toml` |
| 5d | Launcher Controls for Newly Landed Runtime Features | **NEW** (wire after runtime) | **P2** | `apps/victory-launcher/src/{config,ui}.rs` |
| 5e | `pc_check.rs` TDR + AVX2 Checks | **OURS-BETTER / COMPLEMENTARY** | **P2** | `apps/victory-launcher/src/pc_check.rs:730-960` |

---

## Key Blueprints (D6)

1. **`crash.rs` `#894` (P0):** Replace raw pointer reads in `thrown()`/`instruction_bytes()` with `ReadProcessMemory(GetCurrentProcess(), ...)`, handle `info == 0` as `"rethrow"`, write `append_to_log()` BEFORE best-effort stderr (`let _ = writeln!(stderr, ...)`) so broken pipes never lose crash logs.
2. **`crash_dump.rs` (P0):** Pre-spawn parked `victory-crash-dump` worker in `prepare(folder)` (`VICTORY_CRASH_DUMP=small|full|0`, default `small`), copy `Snapshot` (`ExceptionRecord = null`, XSTATE `0x40` cleared), write atomic `.dmp.part -> .dmp` via `MiniDumpWriteDump`, keep newest 3.
3. **`sessionwatch.rs` (P1):** Port `Watch`/`Sample`/`Figure` once-per-minute logger (`VICTORY_SESSION_WATCH`, default ON) wired at `host.rs:15621`, reading DXGI local/budget/shared, `HOST_TEXTURES[1]`, `pool::blocks_bytes()`, `shadow::live_bytes()`, `host::ALIVE`, `copystat::process_memory().1`, `system_commit`.
4. **`HitchCopies` `#315` (P1):** Add `prep_copies`/`back_copies` to `Meter` in `host.rs:15520-15592` to emit `copies_ms`, `copies_mb`, `copyback_ms`, `copyback_mb` on hitch lines.
5. **`safe_mode.rs` (P1):** Pure `plan()`/`apply()` + `CrashMarker` (`safe-mode.marker`) + `on_orderly_shutdown` in `lifecycle.rs` (omitting `MFG_UNLOCKER*`), `--safe`/`--safe-strict` flags + launcher toggle.
6. **`tdr_cmd.rs` + `tdr::note_removal()` (P1):** CLI `victory tdr [--delay N | --reset]` + removal log hint + launcher Tab 3 button.
7. **Launcher P1s:** `#927` `packs.rpf` crash hint in `crash_diag.rs`, `#886` full manifest/blob validation & newest-readable ranking in `save_import.rs`, `#933` `3440x1440` auto-enabling `VICTORY_ULTRAWIDE=1`.
8. **P2 Polish:** `#906` `nvprofile` alias, `#936` F9 overlay scale (`75..200%`), `achievements.rs` + `playtime.rs` + launcher status readout, `startup_report.rs`, `ziplogs.rs` extra files, `pc_check.rs` TDR + AVX2 checks.
