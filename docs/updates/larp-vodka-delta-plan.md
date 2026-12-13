# План внедрения дельта-обновлений `larp-main` (v1.3.x) и `vodka-main` (v0.7.0)

- **База:** ветка `windows10` (`HEAD 6b77d50` + 124 файла интеграции VODKA v0.6.3)
- **Целевая конфигурация:** Windows 10 22H2 x64 · Agility SDK `1.620.2.0` (`620`) · **NVIDIA RTX 4080 Super (16 GB VRAM, Ada)** · **AMD Ryzen 7 7800X3D (8C/16T)** · **64 GB DDR5-6000**
- **Отчёты аудита:** [D1](study/d1-gpu-perf-memory.md) · [D2](study/d2-rt-upscalers-pacing-uw.md) · [D3](study/d3-shader-compiler-visual.md) · [D4](study/d4-hle-saves-audio-loader.md) · [D5](study/d5-fov-screenfx-input-prompts.md) · [D6](study/d6-diag-safemode-ux.md)
- **Политика и инварианты:** 100% соответствие `xtask/src/policy.rs` и `docs/asset-policy.md` Rule #1 (ноль декомпилированных `.hlsl`/игровых байткод-дампов, ноль `.c`/`.h`, ноль `MFG-Unlocker`/Tauri/авто-инжекции `.asi`); слоты `0x107`/`0x10f` свободны (`tests/slots.rs`); все `OURS-BETTER` подсистемы сохраняются без регрессий.

---

## Матрица волн внедрения (строго crate-disjoint!)

### Волна 1 — Базовые крейты + Загрузчик + Шейдерный компилятор (3 параллельных субагента)

| Субагент | Крейты (эксклюзивно) | Состав внедрения | Статус |
|---|---|---|---|
| **W1-Foundation** | `victory-core`, `victory-formats`, `victory-game`, `victory-ultrawide` | `victory-core/switch.rs`; **P0** `gfx.rs` Character ID collision (25 тегов + EXPORT/IMPORT) + `tag.body` clamp + `END`; **P1** `xma.rs` `Carry` (сохраняя `end` clamp + `PacketCursor`); **P0** `hooks.rs` `audio_mix_unlock` (`#930`/`#211`, `0x526_7747`) + `SpatialAudioInit`; **P1** `prompts/mouse_icons.rs` + `MultiLayout` + `#920` `DRIVE_PLATFORM` + **P2** `prompts/nintendo.rs`; **P1** `victory-ultrawide` `#940` Series X backbuffer 128×128 tile + UI padding | ✅ Готово (261/261) |
| **W1-Loader** | `victory-loader` | **P0** `crash.rs` `#894` (`ReadProcessMemory`-safe `thrown()`/`instruction_bytes()`, `append_to_log()` до `write_stderr_best_effort`); **P0** `crash_dump.rs` (`VICTORY_CRASH_DUMP=small\|full\|0`, parked worker, XSTATE clear, keep 3); **P1** `parachute_guard.rs` (`VICTORY_PARACHUTE_GUARD=1`); **P2** `console_insn/insertq_thunk.rs` (`VICTORY_PATCH_INSERTQ` с Win64 SEH unwind) | ✅ Готово (130/130) |
| **W1-Shader** | `victory-shader` | Единая core-epoch пачка (100% `POLICY-OK`, `0x107`/`0x10f` свободны): **P0** `rounded_point_samples` (`0x52a86f2c41d1882b`, `getDimensions` + `1/512` nudge) + **P0** `BARRIER_IN_WIDE` deadlock guard; **P1** `rayquery` (`clamp_tmin` + `order_key`), `gfx10/fields.rs` `image_get_lod` 1D/2D array coords, `lower.rs` `v_cndmask_b32` `write_bits`, `STRIPPED_GONE` + `LOOPS_OPEN` + NVIDIA `922e1d0ee1e19a85` pair route, `opt/guarded_facts.rs` 2-полярная `(T,F)` решётка, `lower/perm.rs` + `SCOPED_PERM`, `collapse_invariant_wave_waterfalls`, `by_hash/lds_bytes.rs` + программный in-place `reflection_fullres.rs` (4 шейдера Ultra GI без единого игрового байта); **P2** `contract_non_strict_fmad`, `legacy_mul` normal-const shortcut, `v_max/min` `same_fsrc` clamp, `gfx10::Words` inline decode (сохраняя кэш `name`!), `scope::with_cell` RAII | ✅ Готово (554 pass, 3/3 slots, 4/4 sources) |

---

### Волна 2 — GPU (`victory-gpu`, 2 последовательных сфокусированных прохода без конфликтов)

| Субагент | Файлы в `victory-gpu` | Состав внедрения | Статус |
|---|---|---|---|
| **W2A-GPU-Core** | `pipeline.rs`, `list.rs`, `list/thin.rs`, `queue/behind.rs`, `placedrt.rs`, `resource.rs`, `refill.rs`, `pool.rs`, `pooled.rs`, `drivercache.rs`, `host.rs`, `descriptor/{setnames.rs,host.rs}`, `descriptor.rs`, `sessionwatch.rs`, `tdr.rs`, `memory.rs`, `pipeline/make.rs` | **P0** `VICTORY_WORKER_STACK_MB` (8 MiB дефолт для `victory-list-*` `#905`), `Front::leave`/`Recording::drop` освобождение `UPLOAD`/`EXTERNAL` (`#910`), 3 фикса Enhanced Barriers в `list.rs` (`SYNC_ALL` `0x81`, `global_takes` ID 1331, `subsumes()`), чистое закрытие окна `SHOWN_IN`/`closes_game_window`/`finish_window_loss` (убрать `process::exit(0)` под локом!); **P1** `VICTORY_OPT_RECORD_PRIORITY`, `placedrt.rs` (`VICTORY_COMMITTED_RT_PLACED` `#3285` с `residency_priority::set_heap`), `list/thin.rs` `promote_pending` + inline steal + `progress_waiters` + `WORKER_QUANTUM` + single-`Vec` chunk reuse, `drivercache.rs` `QueryVirtualMemoryInformation`, `refill.rs` (`#677`) для `pool.rs`/`pooled.rs`, `host.rs` `ChunkSpare` O(1) LIFO + `HostList` `DIRTY_*` + `Deferred::clear()` вне лока + `HitchCopies` (`#315`), `pool.rs` `VICTORY_TEXTURE_ALLOC_INFO_CACHE` (`#758`) + `max_free`, `descriptor/setnames.rs` (`VICTORY_VIEW_SHAPES`), `sessionwatch.rs`, `tdr::note_removal`/`read_values`/`set_value`/`delete_value`; **P2** `release_stale` buffer null (`#910`), `VICTORY_MEMORY_ORPHANS` (`#468`), `VICTORY_KEEP_MIN_FREE_MB` + `Work::wake_targets` | ✅ Готово (803/803) |
| **W2B-GPU-RT-FG-UI** | `streamline.rs`, `streamline/{plan.rs,fsr.rs,fsr_upscale.rs}`, `rr.rs`, `rr/gbuffer.rs`, `draw.rs`, `rt.rs`, `frame.rs`, `reflex.rs`, `overlay.rs`, `overlay/perf.rs`, `host.rs` (`SWAP_BUFFERS`), `shader_cache.rs` | **P0** `#3838` реальные матрицы камеры в Streamline DLSS-G (`clip_to_prev_clip`/`prev_clip_to_clip` + `camera_*` через `71883e40620a567a`, `VICTORY_SLFG_NO_CAMERA=1`); **P1** RR `#695` (`VICTORY_RR_FRESH_FRAMES`, `VIEW` frame stamp, `gbuffer::active(n,depth)`, `complete` guard) + `rr::reset_guides` на `camera.reset`, HWRT `rt.rs` `#669` `OnceCell` `compaction_buffer` + `Kept` кэш декодированных индексов `ALLOW_UPDATE` BLAS, `frame.rs` `VICTORY_EVEN_PACING`, `streamline.rs` событийный `FG_PACE_FENCE` (`SetEventOnCompletion` + sub-1ms spin) + `REARM_GRACE=5` + `SL_PRESENTS`, `overlay/perf.rs` баг >120 FPS (`self.minute`) + очистка `work.drawn`, `overlay.rs` `#936` `VICTORY_PANEL_SCALE` (75..=200% + фикс обрезки глифов `x1`/`y1`); **P2** `VICTORY_REFLEX_SLEEP=0`, `VICTORY_FSR_FG_VERSION` fallback + `FSR_AUTO_EXPOSURE`/`PRE_EXPOSURE`, `VICTORY_SWAP_BUFFERS=2..=4`, `set_vignette_hooked` | ✅ Готово (825/825) |

---

### Волна 3 — HLE (`victory-hle`, 2 последовательных сфокусированных прохода)

| Субагент | Файлы в `victory-hle` | Состав внедрения | Статус |
|---|---|---|---|
| **W3A-HLE-Core** | `modules/{xasync.rs, xgamesave.rs, xgamesave/*, dstorage.rs, dstorage/inflate_cache.rs, dsp.rs, dsp/convolve.rs, dsp/fft.rs, audio.rs, xmem.rs, waits.rs, xuser.rs, lifecycle.rs, kernel.rs, mod.rs}`, `spatial_fallback.rs`, `memcheck.rs`, `achievements.rs`, `playtime.rs`, `runtime.rs` | **P0** `xasync.rs` (`#4913` + UAF fix `Arc<PendingData>` + `AsyncWork`/`Background`/`pending_status`/`FlatBytes`), `xgamesave` асинхронные фоновые сохранения FIFO (`order.rs`, `layout.rs`, `#886`/`#528`/`#942`), `lifecycle.rs` чистое закрытие окна (`closes_game_window` + `window_gone` + `drain_saves` + `on_orderly_shutdown` + `VICTORY_IME_DETACH` + `HWND_TOP` borderless exact), `dstorage` `#827` archive retry + верифицированный short Adler-32 trailer + `#820` `Entry::Replay`; **P1** `dstorage.rs` `lane.unsubmitted.drain(..)` + `u128` clamp, `dsp` `VICTORY_DSP_REVERB=0` dry passthrough + 1024-pt R2C/C2R FFT + AVX2/FMA CMAC (сохраняя async pool, atomic `Status`, silence skip), `spatial_fallback.rs`, `audio.rs` `Arc<Backing>` + `ApuHeapGetState` + `DecoderContext` + XMA carry (сохраняя `VICTORY_AUDIO_LOCK`/60ms/2 workers), `memcheck.rs`, `xmem.rs` `VICTORY_TITLE_MEMORY=title`; **P2** `waits.rs` `u128` clamp, `achievements.rs` + `playtime.rs` | ✅ Готово (475/475) |
| **W3B-HLE-Input-FOV** | `fov.rs`, `screenfx.rs`, `vehicle.rs`, `mousehook.rs`, `mapmouse.rs`, `native_actions.rs`, `settings.rs`, `live.rs`, `modules/gameinput.rs`, `modules/gameinput/{feedback.rs, playstation.rs, haptics.rs, pad_cursor.rs}` | **P0** `fov.rs` (4-режимный FOV 16:9 horizontal, build 1.0.2.1), `screenfx.rs` (живые `vignette`/`film_grain`/`lens_flares` без правки шейдеров), `mousehook.rs` `#824` long-frame hitch fix + `gameinput.rs` `#532` `MouseButtons` short-click latch; **P1** `feedback.rs` + `settings.rs` (`+0x230`) + `haptics.rs` WASAPI `Stop`/`Reset` при нулевой вибрации, `#898` `AutoHid` + single-pad `MotorTarget` rumble (сохраняя 5-LED/BT seq/CRC32/touchpad), `VICTORY_SMOOTH_STEERING`, `#656`/`#896` default keyboard flight (сохраняя `flight_mouse`!) + `pilot_native_actions`, `#667` independent analog LT/RT triggers (с `taps.rs` gate!), `#920` driving/horn `N`/auto-sprint/`PadLayout`; **P2** `VICTORY_MAP_DRAG_INVERT`, `VICTORY_WHEEL_RADIAL_PANELS`, `pad_cursor.rs`; расширение `live.rs` (`fov_*`, `vignette`/`film_grain`/`lens_flares`, `panel_scale`, `smooth_steering_ms`) | ✅ Готово (505/505) |

---

### Волна 4 — Приложения (2 параллельных crate-disjoint субагента)

| Субагент | Крейты (эксклюзивно) | Состав внедрения | Статус |
|---|---|---|---|
| **W4-App** | `apps/victory` (+ `Style::Nintendo` в `victory-game`) | Проводка `audio_mix_unlock`, `spatial_fallback`, `fov::install`, `screenfx::install`, `parachute_guard`, `playtime::track`, `safe_mode.rs` (`--safe`/`--safe-strict`/`safe-mode.marker`), `tdr_cmd.rs` (`victory tdr`), `startup_report.rs`, `#906` `nvprofile` alias, `#933` `3440×1440` авто-ultrawide + защита от двойного `fov_scale` с `victory-ultrawide`, `ziplogs.rs` доп. файлы (`bindings.ini`/`live.toml`/`drawn-pipelines.txt`), обновление `run/prompts.rs` (`Style::Nintendo` + vector mouse icons + `DRIVE_PLATFORM`) | ✅ Готово (218/218) |
| **W4-Launcher** | `apps/victory-launcher` | `#927` диагностика `packs.rpf` в `crash_diag.rs`; `#886` полная валидация манифестов/блобов + newest-readable рейтинг в `save_import.rs`; `#933` авто-включение `check_ultrawide` для `3440×1440`; `pc_check.rs` TDR + AVX2 проверки; новые рабочие контролы и `live.toml`: 4-режимный FOV, `Film Grain` / `Lens Flares` / zero-shader `Vignette`, `Smooth Steering`, `Масштаб F9` (`75–200%`), `Safe Mode`, `Crash Dump (Small/Full/Off)`, `TDR 10с`, `NVIDIA Placed RT (3× VRAM fix)`, `Record Priority`, `Even Pacing`, `Parachute Guard`, индикатор `Время в игре / Достижения` | ✅ Готово (56/56) |

---

### Волна 5 — Полная верификация, сборка и деплой (Координатор)
1. ✅ `cargo clippy --workspace --tests -- -D warnings` и `--all-features --tests -- -D warnings`: **0 warnings**.
2. ✅ `cargo test -p xtask` (`repository_passes_policy`): **9/9 PASS**.
3. ✅ `cargo test -p victory-shader --test slots --test sources`: **3/3 + 4/4 PASS**.
4. ✅ `cargo test --workspace --no-fail-fast -- --test-threads=1 --skip watch:: --skip shadow::`: **2 522 PASS, 0 регрессий** (+342 новых теста; только 62 предсуществующих hardware-GPU SM 6.6/DXR теста в `victory-shader --lib`).
5. ✅ Сборка и деплой в `out\VIctory-FullRT\`:
   - `victory-3d-rtx-pareto-residency.exe` (`23 124 480 B`, `D3D12SDKVersion` + `D3D12SDKPath`, SHA-256 `52BFD7FAA9FE17D9CD8C4E9BDB25B6CC83496A3FB769999DE9EBEE17610F7D00`)
   - `victory-diag.exe` (`27 356 160 B`, `D3D12SDKVersion` + `D3D12SDKPath`, SHA-256 `1C60342E87194C8D28F4BEC2B8FF3F43974629451BED78150138A51960FB6360`)
   - `victory-launcher.exe` (`1 615 360 B`, SHA-256 `0D6F73ECC2B46E8B5D60138A584C9347A654A9124FC94204EA8439FB64378FC0`)
   - `D3D12\D3D12Core.dll` (`1.620.2.0`) подтверждён на месте.
