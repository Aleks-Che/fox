# VODKA (`vodka-main` v0.6.3) — Реестр фичей для сравнительного аудита

- **Источник:** `vodka-main/` — **VODKA v0.6.3** (автор `skuza`, лицензия `GPL-3.0-or-later`), Windows x64 NVIDIA-ориентированный форк `larp` с интеграциями из `larpcity/larp`, **GIMZZY v3.0.0**, **OceanDrive**, **Tequila v0.1.0**, **VI-Ultrawide v0.1.9**, **Darner**, **MiniXS**, **Boxon**, **Community Enhanced larp** и **DropItLikeItsHot**.
- **База сравнения:** наш репозиторий **VIctory** (ветка `windows10`, `HEAD 6b77d50`, Agility SDK `1.620.2.0` / `620`, Pareto Residency, C2 HWRT DXR 1.1, HDR10, DualSense triggers/lightbar/haptics/touchpad, KBM/PS5/Xbox live prompts, 8-вкладочный Win32-лаунчер).
- **Цель:** полный инвентарь всех интересных фичей `vodka-main` по 6 доменам (удобства при игре, оптимизации графики, оптимизации производительности, стабильность, звук/кодеки, компилятор шейдеров, оверлей и диагностика). Каждый домен проверяется отдельным `research`-субагентом с вердиктом (`NEW` / `VODKA-BETTER` / `COMPLEMENTARY` / `EQUIVALENT` / `OURS-BETTER` / `SKIP`) и анализом рисков, после чего формируется мастер-план внедрения (`docs/vodka/vodka-main-integration-plan.md`).

---

## Домен V1 — Производительность GPU/CPU, стабильность D3D12, память и планирование

**Ключевые файлы `vodka-main`:** `crates/larp-gpu/src/{host.rs, host/*, queues.rs, queue.rs, fence.rs, list.rs, list/thin.rs, list/thin/adapt.rs, heapfeed.rs, heapfeed/direct.rs, descriptor/*, byteviews.rs, barriers.rs, drivercache.rs, ownedslab.rs, cardmem.rs, cardmem/placeline.rs, cullfirst.rs, pager.rs, mips.rs, mip_bias.rs, detile_gpu.rs, pieces.rs, watch.rs, shadow.rs, shadow/cold_skip.rs, shadow/objdirect.rs, safecopy.rs, frame.rs, framewaits.rs, submitahead.rs, pipeline/*, slotfree.rs, poolheap.rs}`, `apps/larp/src/subrender.rs`.

| # | Фича | Суть реализации в `vodka-main` | Env / Config |
|---|---|---|---|
| V1.1 | **COM-пиннинг объектов в `thin.rs` (`IUnknown::AddRef`) + адаптация (`thin/adapt.rs`)** | Удерживает COM-ссылки ресурсов/куч/PSO в отложенных тонких списках (`thin.rs`) до завершения исполнения; устраняет `nvwgf2umx.dll 0xC0000005` use-after-free на deferred-потоках | `LARP_THIN_THREADS`, `LARP_THIN_PRIORITY`, `LARP_THIN_CORES` |
| V1.2 | **COM-пиннинг `FenceRef` в очереди (`fence.rs`, `queue.rs`, `#3033`) + `WaitOnAddress` с таймаутом 25 мс** | `Wait`/`Signal` в очереди удерживают ссылку на fence, предотвращая UAF; ожидание через `WaitOnAddress` + `25 ms` safety-net; `ID3D12Fence::SetEventOnCompletion(NULL)` | `LARP_OPT_FENCE_WAIT` |
| V1.3 | **True Async Compute Queue (`queues.rs`, `host/copy_stream.rs`)** | Выделенная `D3D12_COMMAND_LIST_TYPE_COMPUTE` очередь, санитизация compute-барьеров, cross-queue синхронизация для overlap графики и RT/compute | `LARP_ASYNC_COMPUTE` |
| V1.4 | **Split `sendprep` submissions (GIMZZY `host/sendprep.rs`)** | Разбивает тяжёлые сабмиты на 2–3 dependency-closed батча, давая до ~1.29 мс/кадр перекрытия CPU/GPU и +4–7 FPS 1% low | `LARP_SEND_AS_PREPARED`, `LARP_SEND_AS_PREPARED_PARTS`, `LARP_SEND_AS_PREPARED_MIN_WEIGHT` |
| V1.5 | **NVIDIA DXCache Working-Set Trimmer (`drivercache.rs`)** | Периодический `VirtualUnlock` / тримминг кэша драйвера NVIDIA, возвращающий до ~3 ГБ системной ОЗУ без потерь FPS | `LARP_DRIVER_CACHE_TRIM` |
| V1.6 | **Non-blocking `sweepfree` + `cardwait` (`host/sweepfree.rs`, `host/cardwait.rs`)** | Отложенное освобождение ресурсов (`BURY_LAG=64`) без многосекундных статтеров; 1-секундные слайсы `cardwait` с watchdog device-removed | `LARP_SWEEP`, `LARP_BURY_LAG`, `LARP_CARD_WAIT`, `LARP_CARD_WAIT_BOUND_S` |
| V1.7 | **Оптимизации `watch.rs` и `shadow/` (`cold_skip.rs`, `objdirect.rs`)** | 64-way address-striped `JOURNALS[64]` / `WRITE_WATCH_LOCKS[64]`, двухровневая lock-free `PUBLISHED` bitmap, 4 KiB dirty tracking (`DIRTY_4K`), 2 MiB `cold_skip`, lock-free drop pool | `LARP_DIRTY_4K`, `LARP_COLD_SKIP`, `LARP_OBJECT_DIRECT` |
| V1.8 | **Дескрипторы, `heapfeed/direct.rs`, `byteviews.rs`, `descriptor/stage.rs`, `remake` / `pending`** | 8-shard fed heap, zero-copy standing descriptor table, SRV кэш `byteviews`, фикс чёрных квадратов при re-place (`remake` + `with_host_or_pending`), eviction кэшей при удалении кучи (`#1836`) | `LARP_HEAP_DIRECT`, `LARP_HEAP_COALESCE`, `LARP_OPT_FEED_UNLOCKED`, `LARP_OPT_VIEW_MIRROR`, `LARP_VIEW_SHAPES` |
| V1.9 | **Текстурный стриминг, мипы, zoom-stutter и `detile_gpu.rs`** | `LARP_FILLED_LEVELS` (кламп на первый заполненный мип против чёрной земли вблизи), `detile_gpu.rs` с 16 MiB scratch-лимитом + CPU burst fallback + многопоточный row-band detile (`>=16 MiB`), сохранение 3977 MB стриминг-пула (`#2411`, фикс чёрного телефона/карты и мыльных текстур), фикс zoom-in/aim статтеров (v0.6.1–0.6.2), `alias_overlap_limit` (водяной ореол), `placeline` возврат горячих теней в VRAM | `LARP_FILLED_LEVELS`, `LARP_GPU_DETILE`, `LARP_PLACE_MOVE`, `LARP_ALIAS_OVERLAP_LIMIT`, `LARP_COMPACT_TEXTURES` |
| V1.10 | **Компиляция PSO, `cullfirst.rs`, `pipeline/{manifest,blobs,created,samplers}` и потоки** | `cullfirst` (не пропускать depth-pyramid/culling PSO при async), 27 static samplers priming (`samplers.rs` против блочных теней на warm start), warm manifest + RAM/commit headroom guard (`2 GiB / 3 GiB`), `LARP_LAZY_PIPELINES`, `LARP_KEEP_GRAPHICS_PIPELINES`, `LARP_IN_WORLD_PIPELINE_WORKERS`, `LARP_SHED_DXIL`, `LARP_BG_ECORES` + отключение Windows 11 EcoQoS для compile workers | `LARP_CULL_FIRST`, `LARP_LAZY_PIPELINES`, `LARP_KEEP_GRAPHICS_PIPELINES`, `LARP_IN_WORLD_PIPELINE_WORKERS`, `LARP_WARM_MANIFEST`, `LARP_BG_ECORES`, `LARP_SHED_DXIL` |
| V1.11 | **Frame pacing, MMCSS, `safecopy` AVX2, `slotfree` O(N), `arena_keep`, `subrender` 5–8 workers, `mimalloc`, Fat LTO, `_DISABLE_CONSTEXPR_MUTEX_CONSTRUCTOR`** | Гибридный `frame.rs` spin-sleep tail `1.5 ms` + динамический `avrt.dll` MMCSS `"Games"`; 128B unrolled AVX2 `safecopy`; stamped prefix cursor `slotfree`; 256 MB arena keep; 5–8 subrender workers; `mimalloc` allocator; `_DISABLE_CONSTEXPR_MUTEX_CONSTRUCTOR` для D3D12MA | `LARP_MMCSS_RELAY`, `LARP_ARENA_KEEP`, `LARP_SUBRENDER_WORKERS`, `LARP_SUBMIT_AHEAD` |

---

## Домен V2 — Ray Tracing (DXR 1.1), апскейлеры (XeSS 3 / DLSS RR / FG), Frame Warp, Sharpening, HDR, Ultrawide и Погода

**Ключевые файлы `vodka-main`:** `crates/larp-gpu/src/{rt.rs, bvh.rs, xess.rs, xefg.rs, dlss.rs, dlssfg.rs, streamline.rs, rr.rs, rr/*, fsr.rs, fsrfg.rs, ffx.rs, reflex.rs, sharpen.rs, framewarp.rs, mip_bias.rs, hdr.rs, dxgi.rs}`, `crates/larp-ultrawide/src/*`, `apps/larp/src/weather.rs`.

| # | Фича | Суть реализации в `vodka-main` | Env / Config |
|---|---|---|---|
| V2.1 | **Апгрейд HWRT / DXR 1.1 (`rt.rs` 282 KB vs наши 124 KB)** | `PREFER_FAST_TRACE` только на TLAS (фикс утечки солнца в помещения), сохранение `Structure::compactable` при in-place update (фикс пропадания машин при выстрелах), валидация `PERFORM_UPDATE` геометрии/флагов, снятие `ALLOW_COMPACTION` на in-place update (фикс Xid 109 / 10s hang), 2 MiB VRAM `LiveSlab` + oversized BLAS slab, `INSTANCES` `Load4`, sorted-cursor scan (`#2167`), cross-queue `rt_read`/`rt_write` ordering | `LARP_RT_FAST_TRACE`, `LARP_RT_POSITIONS_MB`, `LARP_RT_WHOLE` |
| V2.2 | **Intel XeSS 3.0.2 Super Resolution + Frame Generation 2x–4x (`xess.rs`, `xefg.rs`)** | Поддержка XeSS SR и XeSS Frame Generation (включая 2x/3x/4x на картах NVIDIA RTX 20/30/40/50!), авто-пауза Reflex при активном XeFG | `LARP_UPSCALER=xess`, `LARP_XESS_PATH`, `LARP_XESS_FG`, `LARP_XESS_JITTER`, `LARP_REFLEX_WITH_XEFG` |
| V2.3 | **DLSS Ray Reconstruction (`rr.rs`, `rr/convert.rs`, `rr/gbuffer.rs`)** | Интеграция DLSS RR с G-buffer конвертацией, persistent descriptor ring, `Bias.Current.Color.Mask`, `EnvBRDFApprox2` фикс муара, сохранение title denoisers (фикс красных пятен на стёклах), `RR_PREWARM_SR` + `DLSS_KEEP_SR` | `LARP_RR`, `LARP_RR_PRESET`, `LARP_RR_PREWARM_SR`, `LARP_DLSS_KEEP_SR`, `LARP_TITLE_DENOISERS` |
| V2.4 | **Улучшения DLSS / Streamline / DLSS-G (`dlss.rs`, `dlssfg.rs`, `streamline.rs`, `reflex.rs`)** | Обработка `eWarnOutOfVRAM (39)`, `COPY_SLOTS=12`, 2-кадровый `dlssg_rearm()`, явный `LARP_VSYNC=1` с `is_vsync_support_available`, режимы `Native / DLAA` и `Ultra Quality (0.77)`, 16px выравнивание, RTX 20/30 INT8 DLSS-G (`dlssg_sm86`), raw NVAPI `reflex.rs`, авто-`LARP_MIP_BIAS` (`log2(render_w/display_w) - 1.0`), Series S native TAAU fallback при отключённом апскейлере | `LARP_VSYNC`, `LARP_NO_TEARING`, `LARP_DLSS_INT8`, `LARP_DLSS_INT8_FG`, `LARP_MIP_BIAS`, `LARP_REFLEX` |
| V2.5 | **HDR-safe AMD FidelityFX RCAS / CAS Sharpening (`sharpen.rs`)** | Нативные compute-шейдеры RCAS (default, anti-ringing + denoise) и CAS в perceptual Reinhard пространстве до тонемаппинга — без тёмных ореолов и сломанного bloom | `LARP_SHARPENER=rcas\|cas`, `LARP_SHARPENING` |
| V2.6 | **Frame Warp / Latewarp (`framewarp.rs`)** | Репроекция кадра по последнему повороту камеры для снижения ощутимой задержки ввода (в т.ч. с FG) | `LARP_FRAME_WARP`, `LARP_FRAME_WARP_MAX_DEG`, `LARP_FRAME_WARP_WITH_FG` |
| V2.7 | **Сравнение HDR10 (`hdr.rs` 10.8 KB vs наши 8.8 KB) и Display Modes (`dxgi.rs`, `window.rs`)** | Сравнить HDR10 реализацию (PQ UI, paper white, FSR FG `TRANSFER_PQ`, Per-Monitor DPI v2 borderless placement, `WM_ACTIVATE` Z-order для Alt+Tab) | `LARP_HDR`, `LARP_HDR_PAPER_WHITE`, `LARP_HDR_MAX_NITS`, `LARP_DISPLAY_MODE`, `LARP_BORDERLESS_*` |
| V2.8 | **Встроенный Ultrawide (`crates/larp-ultrawide/` — VI-Ultrawide v0.1.9)** | Нативная поддержка 21:9, 32:9, 16:10 и любых соотношений сторон, масштабирование HUD/меню/экранов загрузки, borderless letterboxing, `uw-options.ini` | `LARP_ULTRAWIDE=1` |
| V2.9 | **Dynamic Weather Fix (`apps/larp/src/weather.rs` 54 KB)** | Опциональный фикс динамической погоды с атомарной установкой 11 хуков и откатом при ошибке | `LARP_WEATHER_FIX=1` |

---

## Домен V3 — Шейдерный компилятор (`larp-shader`) и пост-обработка

**Ключевые файлы `vodka-main`:** `crates/larp-shader/src/emit/{bitcode.rs, bitcode/opt.rs, bitcode/pairs.rs, lower.rs, postfx.rs, f16native.rs, interphigh.rs, meshcounts.rs, meshexact.rs, rayquery.rs, by_hash/*, validator.rs}`, `crates/larp-gpu/src/shader_replace.rs`, `shaders/replace/*`.

| # | Фича | Суть реализации в `vodka-main` | Env / Config |
|---|---|---|---|
| V3.1 | **Критичные багфиксы DXIL оптимизатора `bitcode/opt.rs` (540 KB vs наши 369 KB)** | Фикс красного дыма (`narrow_guarded_selects`, #222), фикс белых катсцен на RTX 50 (`narrow_raw_loads`, #142), OceanDrive `fold_simple_diamonds` + 4-lane descriptor loads, CFG simplification (#3758), `USER_ZERO` фикс чёрных текстур (#2811), `CB_SHADER_MASK` + bounded scalar reads для зеркал/макияжа (#3260/#3261), RDNA4 `size_view_handle` (#1723) | `LARP_SHADER_OPT` |
| V3.2 | **Фиксы точности воды, отражений, теней и FP (`bitcode.rs`, `lower.rs`, `by_hash/*`)** | Water foam fix (`v_mul_legacy_f32` `0*Inf/NaN->0`, `strict_fp_insts` backward cone, `fract() < 1.0` clamp), `#3251` `rcp_quantized`/`rcp_rounded` (4×4 квадраты на воде/стёклах), `#3531` `idle_lds_reads` (CS_CullWaterPatches), `v_mad`/`v_mac` unfused для Z-fighting на коже/одежде, 9 `CS_ShadowRenderTiled*` (`LOOPS_OPEN`), `RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES` в `rayquery.rs`, `SHIFT_STRUCTURE` (`shows_structure`) | (встроено) |
| V3.3 | **Новые проходы GIMZZY (`f16native.rs`, `interphigh.rs`, `meshcounts.rs`, `meshexact.rs`)** | `LARP_F16_NATIVE` (нативные f16 операции), `LARP_INTERP_HIGH_HALF` (фикс `v_interp_p2_f16` high half/clamp/omod), `LARP_MESH_EXACT` (точные `setMeshOutputCounts`), `LARP_MESH_EDGE_FLAGS` | `LARP_F16_NATIVE`, `LARP_INTERP_HIGH_HALF`, `LARP_MESH_EXACT`, `LARP_MESH_EDGE_FLAGS` |
| V3.4 | **Отключение пост-эффектов на уровне шейдеров (`emit/postfx.rs` 40 KB)** | Опциональные (default ON, 0% инвалидации кэша пока не выключены!) переключатели: `Depth of Field`, `Vignette`, `Aim & Speed Vignette`, `Dark Screen Edges`, `Heat Haze` с per-program cache key | `LARP_DEPTH_OF_FIELD`, `LARP_VIGNETTE`, `LARP_AIM_VIGNETTE`, `LARP_DARK_EDGES`, `LARP_HEAT_HAZE` |
| V3.5 | **Механизм `shader_replace.rs` и каталог `shaders/replace/` (~111 HLSL)** | Оценить **строго на соответствие `docs/asset-policy.md` и `xtask/src/policy.rs`** (правило #1, лимит 1 MiB, расширения `.views`/`.interface`): можно ли/нужно ли переносить загрузчик или только общие компиляторные оптимизации, без коммита HLSL-декомпиляций | `LARP_SHADER_REPLACE` |

---

## Домен V4 — Аудио (лечение треска), кодеки, DirectStorage и HLE-стабильность

**Ключевые файлы `vodka-main`:** `crates/larp-hle/src/modules/{audio.rs, apu.rs, dsp.rs, dstorage.rs, dstorage/*, xasync.rs, xmem.rs, xpackage.rs, kernel.rs, lifecycle.rs, placement.rs}`, `crates/larp-hle/src/runtime.rs`, `crates/larp-formats/src/{xma.rs, bcpack.rs}`, `crates/larp-deflate/`, `crates/larp-opus/`, `crates/larp-loader/src/console_insn.rs`.

| # | Фича | Суть реализации в `vodka-main` | Env / Config |
|---|---|---|---|
| V4.1 | **Комплексное лечение треска звука (GIMZZY v3.0.0 + LarpCity)** | Поток XMA на `THREAD_PRIORITY_TIME_CRITICAL` + MMCSS `"Pro Audio"` с сохранением при `SetThreadPriority`; MXCSR FTZ+DAZ (`0x8040`) на всех игровых/аудио потоках против спайков денормалов; 60 ms XMA decoded-ahead lead buffer; пулинг буферов XMA/Opus; неблокирующий `try_lock()` refill в `advance_read()` с фиксом ring wrap; 50 ms `dry_since` hold; асинхронный Opus и DSP-свёртка (`LARP_AUDIO_ASYNC`); 2-worker XMA decode (`#2458`) | `LARP_AUDIO_ASYNC`, `LARP_AUDIO_BUFFER_MS`, `LARP_AUDIO_PRIORITY`, `LARP_DENORMALS`, `LARP_PRIORITY_BOOST`, `LARP_XMA_HOLD_MS`, `LARP_XMA_REFILL` |
| V4.2 | **Ускорение декодеров XMA, BCPack, Deflate, Opus** | O(1) XMA `PacketCursor` + 2-level VLC + `quant_table()` в `xma.rs`; AVX2 BCPack + byte-exact BC7 dict decode (`#7aecddd`); `zlib-rs` SIMD deflate / `larp-deflate` (`libdeflate`); `opus-pure` / `larp-opus` (`libopus`) + оценка совместимости с `xtask policy` (без `.c`/`.h` или через crates.io!) | `LARP_INFLATE`, `LARP_OPUS` |
| V4.3 | **DirectStorage ускорение и стабильность (`dstorage.rs`, `dstorage/*`, `xasync.rs`)** | Per-worker `ReOpenFile` handle pool (`#3951`, ~4× быстрее параллельное чтение RPF); `inflate_cache.rs` кэш декомпрессии; RAM-capped workers & exact 48B store keys (`#1549`); lifetime-пиннинг `IDStorageFile` и `xasync`; cleanup unrun mip-reads (`#2231`); классы приоритетов DirectStorage; фиксы гонок `XTaskQueueTerminate`/`XAsyncGetStatus` (`#2217`/`#2287`) и `xmem` placeholder joins (`#2392`) | `LARP_DSTORAGE_WORKERS`, `LARP_DSTORAGE_CACHE_GB`, `LARP_INFLATE_CACHE_MB` |
| V4.4 | **Стабильность HLE/Loader (`console_insn.rs`, `runtime.rs`, `placement.rs`, `xpackage.rs`, `lifecycle.rs`)** | Load-time бинарное патчирование `CLZERO` для CPU Intel (`LARP_PATCH_CLZERO`); `LARP_GAME_LANGUAGE` (выбор одного из 13 языков игры через `GetUserDefaultLocaleName` / `XPackageGetUserLocale`); `SetThreadExecutionState` защита от засыпания экрана; headless exit guard; symmetric dual-CCD L3 domain pinning (`placement.rs`); save-slot recovery & identity checks (`xgamesave.rs`); опт-аут от Windows 11 EcoQoS (`PROCESS_POWER_THROTTLING_EXECUTION_SPEED`) | `LARP_PATCH_CLZERO`, `LARP_GAME_LANGUAGE`, `LARP_CORES` |

---

## Домен V5 — Удобства управления (KBM, Raw Mouse, Native Actions), промпты и контроллеры

**Ключевые файлы `vodka-main`:** `crates/larp-hle/src/{mouselook.rs, native_actions.rs, vehicle.rs, firstperson.rs, modules/gameinput.rs, modules/gameinput/*}`, `crates/larp-game/src/prompts*`.

| # | Фича | Суть реализации в `vodka-main` | Env / Config |
|---|---|---|---|
| V5.1 | **Dedicated Raw Mouse `HWND_MESSAGE` Thread + `AtomicPair` + снятие лимита поворота 330°/с** | Выделенный поток сырого ввода мыши без блокировки на UI-цикле + lock-free `AtomicPair` + опциональное снятие консольного клампа скорости камеры (`0x87_52D4`, `LARP_TURN_LIMIT`) для плавных motion vectors при DLSS/FG | `LARP_MOUSE_RAW_THREAD`, `LARP_TURN_LIMIT` |
| V5.2 | **Native RAGE Actions (`native_actions.rs` 70 KB) + улучшенный `vehicle.rs` и `mouselook.rs`** | `WheelUp`/`WheelDown` смена оружия (не ломает карту/меню), `H` фары без приседания, `G` быстрый бросок/детонация, `X` смена плеча при прицеливании, `Ctrl` ныряние под воду, `RMB` стрельба из машины/лодки без торможения и колеса оружия, 0 мс детекция правого стика в мини-играх (взлом/рыбалка), дверь фургона без Alt, фиксы радио/гудка в авто, `[`/`]` живая AimSensitivity, `F5` Force On-Foot, `F6` cursor lock, `F8` цикл `VehicleAutoCenter` | `LARP_MNK`, `LARP_MNK_BINDINGS` |
| V5.3 | **Горячая перезагрузка `bindings.ini`, `LARP_HIDE_PAD_CURSOR`, фикс первого меню (#756/#781), First-Person (`F7`)** | Live hot-reload `bindings.ini` без перезапуска, скрытие курсора геймпада при KBM, работа ввода в первом меню во время фоновой компиляции, быстрый переключатель `F7` первого лица, zero-alloc keyboard polling (`#2151`) | `LARP_HIDE_PAD_CURSOR`, `LARP_FIRST_PERSON` |
| V5.4 | **Сравнение промптов (`prompts.rs` 54 KB vs наши 46 KB) и DualSense (`playstation.rs`, `haptics.rs`, `touchpad.rs`, `ps5_trigger.rs`)** | Проверка свежих фиксов в `vodka-main`: `(R)` промпты правого стика для KBM, авто-переключение KBM↔PS5↔Xbox, native HID DualSense/DS4 USB+BT без `SDL3.dll`, улучшения `haptics`/`touchpad`/`ps5_trigger` относительно нашей реализации | `LARP_PROMPTS`, `LARP_DUALSENSE`, `LARP_DS_*` |

---

## Домен V6 — Оверлей F9, живые настройки мира/FPS (`settings.rs`), диагностика и UX лаунчера

**Ключевые файлы `vodka-main`:** `crates/larp-gpu/src/{overlay.rs, overlay/perf.rs, overlay/font.rs, stall.rs, aftermath.rs}`, `crates/larp-game/src/settings.rs`, `crates/larp-hle/src/{settings.rs, settings/file.rs, settings/menu.rs, population.rs, rainrange.rs}`, `crates/larp-loader/src/{crash.rs, stacks.rs}`, `launcher/src-tauri/src/{pcsetup.rs, process.rs, bindings.rs, save_import.rs}`.

| # | Фича | Суть реализации в `vodka-main` | Env / Config |
|---|---|---|---|
| V6.1 | **F9 Performance Overlay (`overlay.rs`, `overlay/perf.rs`, `overlay/font.rs`) + Pipeline Banner** | Переключение `F9`: Off → Simple (компактный 2-строчный HUD: FPS, FG rate, frametime, 1% low в O(N)) → Full (график frametime, GPU/CPU, busiest thread, RAM, разбивка VRAM, прогресс пайплайнов); управление баннером компиляции `LARP_HIDE_PIPELINE_BANNER` / `LARP_PIPELINE_BANNER=startup`; синхронизация темы оверлея | `LARP_PERF_OVERLAY`, `LARP_OVERLAY_THEME`, `LARP_HIDE_PIPELINE_BANNER`, `LARP_PIPELINE_BANNER` |
| V6.2 | **Живые слайдеры мира и производительности (`larp-game/src/settings.rs`, `population.rs`, `rainrange.rs`)** | Настройка `Draw Distance` (`LARP_DRAW_SCALE`), `Crowd Density` (`LARP_CROWD_DENSITY`), `Traffic Density` (`LARP_TRAFFIC_DENSITY`), `Motion Blur`, 20 FPS cap, фикс коммита живого FPS-лимита, `rainrange.rs`, `LARP_LIGHT_REFRESH` | `LARP_DRAW_SCALE`, `LARP_CROWD_DENSITY`, `LARP_TRAFFIC_DENSITY`, `LARP_FRAME_RATE`, `LARP_LIGHT_REFRESH` |
| V6.3 | **Внутриигровое меню `F10` (`larp-hle/src/settings/*`)** | Быстрый in-game оверлей настроек (графика, апскейлеры, резкость, пост-эффекты, управление, живое переназначение клавиш) — оценить сложность и ценность для VIctory | `settings.ini` |
| V6.4 | **Диагностика зависаний, хитчей и классификатор крашей (`stall.rs`, `crash.rs`, `stacks.rs`, `process.rs`)** | 20-секундный watchdog дамп стеков при зависании (`LARP_STALL_S`), хитч-логгер (`LARP_HITCH_MS`), понятная классификация крашей в логе/лаунчере (VRAM OOM vs нехватка pagefile 1455 vs `0x887A0006` vs `0xC0000005` vs assert `+0x...`) | `LARP_STALL_S`, `LARP_HITCH_MS`, `LARP_STACKS`, `LARP_TITLE_WATCHDOG` |
| V6.5 | **Удобства Win32-лаунчера (идеи из `pcsetup.rs`, `save_import.rs`, `process.rs`)** | Предстартовые проверки (pagefile по всем дискам, HAGS, авто-`nvprofile`, диагностика краша после ненулевого выхода, импорт сохранений), НЕ перенося Tauri/WebView2 (оставляем наш лёгкий нативный Win32 Rust-лаунчер!). Явный skip-лист: `MFG-Unlocker`, Tauri/WebView2, небезопасные `.asi` инжекторы без явного запроса | (GUI `apps/victory-launcher`) |

---

## Статус аудита (Фаза 2)

| Домен | Отчёт субагента | Статус |
|---|---|---|
| **V1** — GPU/CPU Perf, Stability, Memory & Scheduling | [v1-gpu-core-perf.md](study/v1-gpu-core-perf.md) | ✅ Готово |
| **V2** — HWRT, XeSS 3, DLSS RR/FG, Sharpen, FrameWarp, HDR, Ultrawide, Weather | [v2-rt-upscalers-graphics.md](study/v2-rt-upscalers-graphics.md) | ✅ Готово |
| **V3** — Shader Compiler (`bitcode/opt`, passes, `postfx`) & `shaders/replace` Policy | [v3-shader-compiler.md](study/v3-shader-compiler.md) | ✅ Готово |
| **V4** — Audio Crackling Cure, Codecs, DirectStorage & HLE Stability | [v4-audio-codecs-hle.md](study/v4-audio-codecs-hle.md) | ✅ Готово |
| **V5** — Raw Mouse, Turn Limit, Native Actions, KBM/Vehicle, Prompts & DualSense | [v5-input-gameplay-conveniences.md](study/v5-input-gameplay-conveniences.md) | ✅ Готово |
| **V6** — F9 Overlay, Live World/FPS Sliders, F10 Menu, Crash/Stall Diag & Launcher UX | [v6-overlay-settings-ux-diag.md](study/v6-overlay-settings-ux-diag.md) | ✅ Готово |
