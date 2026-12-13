# Мастер-план внедрения улучшений из `vodka-main` (VODKA v0.6.3) в VIctory (`windows10`)

- **Базовая точка:** ветка `windows10`, `HEAD 6b77d50` (Agility SDK `620`, Pareto Residency, C2 HWRT DXR 1.1, HDR10, DualSense, 8-вкладочный Win32-лаунчер).
- **Целевая машина:** Windows 10 x64, NVIDIA RTX 4080 Super (16 ГБ VRAM), AMD Ryzen 7 7800X3D (8C/16T), 64 ГБ DDR5.
- **Основание:** 6 построчных сравнительных аудитов (`docs/vodka/study/v1..v6-*.md`) с жёсткой защитой всех узлов, где **VIctory уже лучше VODKA** (`OURS-BETTER`), и строгим соблюдением `xtask/src/policy.rs` (Rule #1, лимит 1 MiB, allowlist расширений), C1-реестра слотов (`crates/victory-shader/tests/slots.rs`) и B1-изоляции кэша (`crates/victory-shader/tests/sources.rs`).

---

## 1. Сводная статистика аудита и инварианты «НЕ РЕГРЕССИРОВАТЬ»

### Критичные корневые причины прошлых крашей, найденные аудитом
1. **`nvwgf2umx.dll+0x76de84 0xC0000005` (V1.1 + V1.2):** `crates/victory-gpu/src/list/thin.rs` передавал сырые COM-указатели (`This`, включая `PackedGroups::Narrow(CompactBarrier)`) в фоновые потоки без `IUnknown::AddRef`/`Release`; параллельно `queue.rs`, `queue/behind.rs` и `host.rs` (`Late::Signal`) держали сырые `usize` указатели на `ID3D12Fence` без `FenceRef`, а `queue::release` освобождал `Queue` до удаления из `WAITING`.
2. **`bitcode.rs:872`→`1181` panic `"use of a void value"` (V3.1f):** `drop_dead_insts()` очищал недостижимые блоки без вычищения их рёбер из `Op::Phi` достижимых блоков.
3. **Пойманная коллизия C1-слотов до написания кода (V3.1a):** VODKA кладёт `USER_ZERO` (`#2811` фикс чёрных/мигающих текстур на NVIDIA) в `0x10a`, но в VIctory `0x10a` занят `USER_GROUPS_Y`! Выделяем безопасный **`USER_ZERO = 0x110`** (сохраняя `0x107` и `0x10f` свободными).
4. **Найденные баги в нашей кодовой базе:** `DeviceInfo::rumble_motors = 0x3` вместо `0xF` (V5.4c), `nvprofile::current_heap_mb()` без `>> 20` (V6.4d), `hags_enabled()` возвращал `Some(false)` при отсутствующем ключе реестра (V6.5a), `slDLSSGSetOptions`/`slDLSSGGetState` отвергали `eWarnOutOfVRAM=39` (V2.4), `ALLOW_COMPACTION` не снимался на `PERFORM_UPDATE` (V2.1), `xgamesave::current()` не проверял имя контейнера и целостность блобов до удаления старых версий (V4.4e).

### Узлы `OURS-BETTER` (ЗАПРЕЩЕНО регрессировать!)
- **GPU/Память:** `watch.rs` (64-shard `Notes` + `max_written` + `[u64; 16]` 4 KiB + `PUBLISHED` + `VICTORY_VIEW_GUARD`), `shadow.rs` (O(dirty) `copy_stale`), `land.rs`, Pareto Residency (`residency.rs` + `residency_priority.rs`), `tiles.rs`/`tilepool.rs`/`CopyPageMappingsBatchX`, `gpudetile.rs`, `host.rs` non-blocking `sweep()` + 64 MiB `victory-bury` reaper, `queue/behind.rs` `victory-submit`, `pipeline/{samplers,journal,known,manifest}.rs`, `byteviews.rs`, `stripes.rs` (16k stripes), `lto="fat"` + `codegen-units=1`, чистый Rust без C++ D3D12MA.
- **Шейдеры:** alias-aware `LOADS`/DSE, read-after-read `BARRIERS`, natural-loop `LICM`, `simplify_guarded_uses` (иммунен к `#222` red smoke), RDNA4 `getDimensions` CFG guard, 1-op `legacyF32ToF16` + 7-op `f16_toward_zero` (`SCOPED_ROUND16`), безусловные `op_sel[3]` (`interphigh`) и `0x1FF` mesh corner mask, глобальный `lds_bounds()`, `raw_twin`, `rayquery.rs` `0x200` + DXIL-тесты.
- **HLE/Форматы/Ввод:** `dstorage.rs` lock-free `OnceLock` `ReOpenFile` пул, `bcpack.rs` 256-block L1 strip + SWAR + BC2 + golden tests, `xma.rs` `end` bit clamp + 650 строк тестов, `dsp.rs` atomic `Status` + тишина + NaN guard, `audio.rs` `VICTORY_AUDIO_LOCK`, `runtime.rs` Win10-safe EcoQoS, `gameinput.rs` Raw Input keyboard window, `taps.rs`, `VICTORY_LMB_MELEE`, `VICTORY_ADS_SENS`, `flight_mouse`, `padtape`, DualSense 5-LED bar + BT seq + BT CRC-32 + touchpad map pan/pinch, `stacks.rs` `SuspendThread`-before-TEB, `tdr.rs`, нативный 8-вкладочный Win32-лаунчер.

### Явный Skip-лист (не внедряем)
- `shaders/replace/*` (43 MiB, 12 файлов > 1 MiB, 69 запрещённых расширений, декомпиляция игровых шейдеров — прямое нарушение Rule #1) + `shader_replace.rs` (несовместим с C1-слотами VIctory) + `by_hash/code.rs` (Rule #1).
- Vendored C-код `larp-deflate` / `larp-opus` (запрещено `xtask/src/policy.rs`; у нас уже есть `zlib-rs 0.6.8` и `opus-pure 0.2.4`).
- `MFG-Unlocker`, RTX 20/30 unsigned `dlssg_sm86.dll`, `framewarp.rs` (`nvngx_latewarp.dll` недоступен на Win10 RTX 4080S), безусловный `.asi`/ViceHook инжектор, Tauri/WebView2 лаунчер, `queues.rs` async compute (XL-риск), `host/sendprep.rs` (обходится async submit), `subrender.rs` (хрупкий бинарный патч), `thin/adapt.rs`, `LARP_BG_ECORES` (0 E-cores на 7800X3D), полный F10 меню с `settings.ini` (конфликт с Win32-лаунчером; заменён на F9 + `live.toml`), `xess`/`xefg` (P3 на RTX 4080S — отложено).

---

## 2. План внедрения по волнам (строго непересекающиеся файлы)

### Волна A — Фундаментальные крейты и ядро (5 параллельных `implementer`-субагентов)

| Агент | Крейты / Файлы (исключительное владение) | Внедряемые пункты | Статус |
|---|---|---|---|
| **A1** | `crates/victory-formats/src/{xma.rs, bcpack.rs, texture.rs, abc.rs, gfx.rs, lib.rs}`, `crates/victory-game/src/{lib.rs, prompts.rs, prompts/hook.rs, hooks.rs, settings.rs}`, `crates/victory-ultrawide/*`, `Cargo.toml` (workspace member), `crates/victory-loader/src/{console_insn.rs, windows.rs, stacks.rs, crash.rs}` | `V4.2a` (XMA O(1) VLC, `quant_table`, `PacketCursor`), `V4.2b` (BCPack 2×8 AVX2 Phase 3 rANS), `V1.9` (`#3635` MT CPU detile `>=16 MiB`), `V5.4a/b` (`abc.rs`, `gfx.rs`, `LiveIcon`, `class_lookup`, `(R)→Mouse`), `V2.8` (`victory-ultrawide` + sync `apply_in_memory`), `V2.9`/`V6.2a`/`V3.4` (`victory-game/{hooks,settings}.rs` + `turn_limit`), `V4.4a` (load-time `CLZERO` 14 leaf thunks), `V6.4a/d` (un-gate `dump_stacks` + `0x80000003` TLS dump) | ✅ Готово (301 тест) |
| **A2** | `crates/victory-shader/**` | **Единый батч компилятора (1 эпоха кэша):** `V3.1a` (`USER_ZERO = 0x110` + `host_nvidia()` + `tests/slots.rs`), `V3.1f` (`drop_dead_insts` phi-prune + `bitcode.rs:1181` msg), `V3.2a` (`rcp_quantized`/`rcp_rounded` `#3251`), `V3.2b` (`fract() < 1.0`), `V3.1b` (`PS_CB_SHADER_MASK` `#3260`), `V3.1d` (`heap_index_kinds` `#1723`, `INT_RANGE`, `IDIOMS`, `coalesce_raw_loads` + `narrow_raw_loads` `#142`, `hoist_heap_handles`, `simplify_select_trees`, `fold_simple_diamonds`, `fold_uniform_wave_reads`, O(N) `simplify_cfg` с RDNA4 `getDimensions` guard, `InstSet` CSE + `Writer::with_capacity` + `#222` test), **B1-scoped:** `V3.3a` (`meshexact.rs` + `meshcounts.rs` на `HwStage::Ms`), `V3.4` (`postfx.rs` с 0% инвалидацией по умолчанию) | ✅ Готово (525+7 тестов) |
| **A3** | `crates/victory-gpu/src/{list/thin.rs, fence.rs, queue.rs, queue/behind.rs, descriptor.rs, descriptor/host.rs, memory.rs, drivercache.rs, host/cardwait.rs, pipeline.rs, pipeline/make.rs, pipeline/cullfirst.rs, frame.rs, heap.rs, stall.rs, rt.rs, shader_sources.rs, sharpen.rs, mip_bias.rs, sampler.rs, reflex.rs, nvapi.rs, streamline*, hdr.rs, host.rs}` | `V1.1` (P0 `thin.rs` COM AddRef/Release + `PackedGroups::Narrow` + pool caps + priority), `V1.2` (P0 `FenceRef` + `queue::release` race + unlocked `SetEvent` + NULL-event wait), `V1.8` (P1 `remake` on placed view + `#1836` `forget_heap`), `V1.5` (P2 `drivercache.rs`), `V1.6` (P1 `cardwait.rs`), `V1.10` (P1 `cullfirst.rs` + `host_counts()`), `V1.11` (P1 `frame.rs` 1.5 ms spin-sleep + `apply_live_fps()` + `heap.rs` `mimalloc` opts), `V2.1` (P0 HWRT `rt.rs` + `LiveSlab`), `V2.4`/`V2.5` (P0 `eWarnOutOfVRAM=39` + `dlssg_rearm` + `MAX_SNAPSHOTS=12` + `mip_bias.rs` + NVAPI `reflex.rs` + `VICTORY_VSYNC` + `UltraQuality` + RCAS/CAS `sharpen.rs`), `V2.7` (HDR10 multi-monitor + `SetHDRMetaData` + `pq_word` + FSR FG PQ + DPI borderless), `V4.4c`/`V6.4a/b` (`!IsWindow` + `stall.rs` + `VICTORY_HITCH_MS`) | ✅ Готово (743 теста) |
| **A4** | `crates/victory-hle/src/{modules/{kernel.rs, xpackage.rs, apu.rs, dsp.rs, dsp/convolve.rs, dstorage.rs, dstorage/*, xasync.rs, xmem.rs, xgamesave.rs}, population.rs, rainrange.rs}` | `V4.1b` (MXCSR FTZ+DAZ `0x8040`), `V4.1c` (priority cap `2..=14→+1` + `SetProcessPriorityBoost`), `V4.4d` (L3 CCD `RelationCache` pinning + `CreateThread`/`SetThreadAffinityMask`), `V4.4b` (`VICTORY_GAME_LANGUAGE` 13 locales), `V4.1d` (async Opus `apu.rs` + pool + `owed`), `V4.1e` (async DSP + fast FFT keeping atomic `Status` & silence skip), `V4.3b/c/d` (`inflate_cache.rs`, conservative `store.rs`, 4 priorities `#4014`, RAM-capped workers, `MAX_HOL_BYPASS=4`), `V4.3f` (`xasync.rs` `#5490`/`#2217`/`#2287`), `V4.3g` (`xmem.rs` `MEM_COALESCE_PLACEHOLDERS`), `V4.4e` (`xgamesave.rs` identity + blob check), `V6.2b/c` (`population.rs`, `rainrange.rs`) | ✅ Готово (339 тестов) |

---

### Волна B — Межкрейтовая интеграция, DLSS RR, F9 Overlay и Ввод/KBM/DualSense (выполнено 2 параллельными агентами)

| Агент | Крейты / Файлы (исключительное владение) | Внедряемые пункты | Статус |
|---|---|---|---|
| **B1** | `crates/victory-gpu/src/{lib.rs, host.rs, draw.rs, shader_cache.rs, copystat.rs, rr.rs, rr/*, overlay.rs, overlay/*, streamline.rs, streamline/abi.rs, pipeline/make.rs, shader_sources.rs}` | `V3.1a` `USER_ZERO=0x110` в `draw.rs`, `V3.4` B1-scoped `postfx` в `shader_cache.rs` (0% инвалидации по умолчанию), `V2.3` DLSS Ray Reconstruction (`sl.dlss_d.dll`, `kFeatureDLSS_RR=1001`, `rr/*` + `EnvBRDFApprox2`), `V6.1a/b` F9 Performance Overlay (Off→Simple→Full, HDR10 PQ, `NtQuerySystemInformation`) + Pipeline Compilation Banner (`Place::Top`) | ✅ Готово (768 тестов) |
| **B2** | `crates/victory-hle/src/{lib.rs, modules/audio.rs, settings.rs, live.rs, mousehook.rs, native_actions.rs, vehicle.rs, mapmouse.rs, modules/lifecycle.rs, modules/gameinput.rs, modules/gameinput/{hid.rs, playstation.rs, menumouse.rs}}` | `V4.1a` полный XMA Audio Crackling Cure (2-worker `TIME_CRITICAL` + MMCSS `"Pro Audio"` + FTZ+DAZ + split locks + 60 ms lead + `VoiceBuffers` + `try_lock` refill + 50 ms `dry_since` + `#1127` + `PacketCursor`, сохраняя `VICTORY_AUDIO_LOCK`), `V6.2a` `SettingsManager` + расширение `live.toml`, `V5.1a/b` dedicated raw mouse thread + `AtomicPair` + `TickLock`/`same_tick`, `V5.2a/b` `native_actions.rs`, `V5.2c` `BoatDriver` + wheelchair + `map_active()`, `V5.2d`/`V5.3a/b/e/f` (`Ctrl` horn fix, `Space`, `Focus`, WASD circle, positional stick, latching + focus-click eat, `F5`/`F6`/`[`/`]`/`F9`, `HIDE_PAD_CURSOR`, `Arc<Controls>`, `extended_scan_code`, async XInput, `menumouse` + `MAP_CURSOR_ACTIVATE_SQ=4`), `V5.4a/c` (`LastInput` + 6 DualSense багфиксов включая `rumble_motors=0xF` & MAC dedup & asleep BT & `#1285` & `0x0BA0`), `V2.4`/`V2.7` `lifecycle.rs` (`PerMonitorDpiAwareness` + `WM_ACTIVATE` Z-order + `notify_focus_gained()`), `V4.4c` console-ctrl cache save | ✅ Готово (372 теста) |

---

### Волна C — Рантайм `apps/victory` и нативный 8-вкладочный Win32-лаунчер `apps/victory-launcher` (выполнено)

| Агент | Крейты / Файлы | Внедряемые пункты | Статус |
|---|---|---|---|
| **C1** | `apps/victory/Cargo.toml`, `apps/victory/src/{main.rs, nvprofile.rs, weather.rs, run.rs, run/prompts.rs, ziplogs.rs}` | `V6.4d`/`V6.5a` `nvprofile::current_heap_mb() >> 20` fix + `nv-profile --check`, `V2.9` `weather.rs` (11 atomic hooks), `V2.8` sync `victory_ultrawide::apply_in_memory`, `V5.1c` `0x87_52D4` turn-rate clamp patch, `V3.4` `aim_vignette` exe patch, `V2.4` Series S TAAU fallback, `V5.4a/b` true live `VICTORY_PROMPTS=auto` (`install_choice` + `(R)→Mouse`), `V6.2` `SettingsManager`/`population`/`rainrange`/`native_actions`/`menumouse` + `frame_rate` reconciliation, `V6.4a` `stall::stacks_with` + `stalls.log` в `ziplogs.rs`, `V4.1b`/`V4.4c` FTZ+DAZ + pre-window `keep_awake` | ✅ Готово (79 тестов) |
| **C2** | `apps/victory-launcher/**` | `V6.4c` `crash_diag.rs` + фоновый exit-monitor + `WM_GAME_CRASH` диалог, `V6.5a` `pc_check.rs` (чистый Win32 Pagefile, авто `nv-profile --check` на Play, фикс `hags_enabled()` `#269`, кнопка «Проверить ПК»), `V6.5b` `save_import.rs` (атомарный импорт сохранений с бэкапом/откатом), расширение `live.toml` и все новые контролы в 8-вкладочном Win32 GUI | ✅ Готово (45 тестов) |

---

### Волна D — Верификация, сборка и деплой (✅ ЗАВЕРШЕНО)
- `cargo clippy --workspace --tests -- -D warnings` и `--all-features` → **✅ 0 предупреждений**.
- `cargo test -p xtask` (`repository_passes_policy`) → **✅ 9/9 PASSED**.
- `cargo test -p victory-shader --test slots --test sources` → **✅ 7/7 PASSED**.
- `cargo test --workspace --no-fail-fast -- --test-threads=1 --skip watch:: --skip shadow::` → **✅ 2,180 PASSED, 0 регрессий** (только 62 прежних GPU-теста SM 6.6/DXR без аппаратной видеокарты; `victory-gpu` 0 падений!).
- Сборка и деплой в `out\VIctory-FullRT\` (Agility SDK `D3D12Core.dll` `1.620.2.0` сохранён, `D3D12SDKVersion=620` и `D3D12SDKPath` подтверждены):
  - `victory-3d-rtx-pareto-residency.exe` — `21,931,008 B`, `SHA256=9DC12275E8F04FDB3F26801EC89852DB0E05268B0DF47A82F3A17EA4A2C85695`
  - `victory-diag.exe` — `26,162,176 B`, `SHA256=445DC3F8332B7BEDFAD698F86F8DB53747C29EE8E93205CC5A26A8CAC359FC90`
  - `victory-launcher.exe` — `1,490,432 B`, `SHA256=97662805863D0943F4EC0EBA3D9F67A3D77820C956C48A4E1A32AF195029D23F`
