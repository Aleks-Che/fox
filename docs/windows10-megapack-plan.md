# План будущего мега-пакета обновлений для ветки `windows10`

- **Дата:** 2026-12-09
- **База:** ветка `windows10` (`HEAD = 04cf5c8`, Пакет AN)
- **Проанализированные ветки (последние коммиты, read-only diff):**
  - `foxhound` — коммит `0411208` (`78c48d5..0411208`, 192 файла, `+45 585 / -5 133`)
  - `victory-nvidia-repo` — коммит `5634cc7` (`ef71c06..5634cc7`, 177 файлов, `+74 640 / -5 688`)
  - `orig_update` — коммит `c5b63be` (`cd25579..c5b63be`, 72 файла, `+7 527 / -534`)
- **Связанный отчёт:** `docs/windows10-optimization-progress.md`

---

## Что у `windows10` (`04cf5c8`) уже лучше, чем у соседей (НЕ ломать при переносах)

- **Enhanced Barriers & Narrow UAV/Indirect/WAR/Tex** (`VICTORY_NARROW_*`, `6b7123e`) — уже опустили GPU-время RTX 5090 до `22.4–25.5 ms`.
- **Горячий путь дескрипторов (`04cf5c8`):** 65 536-слотовый `ListViews` с разделением `buf_made`/`made`, точечный `HostTexture::view_gen`, 512-слотовый `CbvStage`, `SharedTables` на `RwLock` + атомиках, 256-слотовый TLS `raw_view_cached`, батчевый `retire_resource_batched`.
- **Сабмит и память:** `VICTORY_ASK_SPREAD=1` (оптимальные для Win10 `MAX_VIEW_BUCKETS=4 / SPREAD_CHUNK=64 MiB / UNDER_THREADS=8`), `CARD_COMPARE_BATCH` + FIFO-кольца, `split_send` + `SendPreludeBundle`, `classify_landed_runs`, Copy Engine `sync_bake` (`ahead::drain`), `upq.rs`, `dxr.rs` (pre-answer compacted size), `LOCAL_SHAPES` TLS (`descriptor.rs`).

---

## Волна 1 — Критические фиксы багов, крашей и переносимости на другую машину *(без пересборки кэша шейдеров)*

### 1.1. Подтверждённые баги, прямо сейчас живущие в `windows10`
1. **NVIDIA off-by-one лимит динамических дескрипторов (`victory-nvidia-repo`: `descriptor/host.rs`)**
   - Сейчас `descriptor/host.rs:2121` (`if null < PORTABLE_VIEWS`) на NVIDIA (где `null = 999 999 < 1 000 000`) жёстко режет динамические слоты до `262 144` и **игнорирует `VICTORY_DYNAMIC_SLOTS`**.
   - Фикс `dynamic_slots_for`: дефолт **393 216** слотов + честная поддержка `VICTORY_DYNAMIC_SLOTS`. Убирает риск исчерпания слотов/дропа draw-вызовов при стриминге.
2. **Обрезанный `.take(64)` поиск буферов (`victory-nvidia-repo`: `shadow.rs`)**
   - В `shadow.rs:6508, 6556, 6708, 6946` поиск `BUFFERS` обрывается после 64 записей и промахивается мимо внешнего буфера при плотной субаллокации. Замена на точный `Buffers::max_size()`.
3. **Монотонная утечка `BY_ADDRESS_CARD` (`foxhound`: `shadow.rs`, `VICTORY_BY_ADDRESS_ALIVE`)**
   - Счётчик `USED` никогда не уменьшается при `Drop`/ошибке — в длинной сессии новые тени начинают сваливаться в медленную RAM.
4. **Невалидные алиас-копии `E_INVALIDARG` (`victory-nvidia-repo`: `texture.rs`)**
   - `Through::fits` проверяет subresource count/форматы перед переиспользованием кэша `THROUGH`.
5. **Нелегальный `ALIASING`-барьер на committed-текстурах (`orig_update`: `pool.rs`, `texture.rs`)**
   - `pool::in_block(texture)` в `record_upload` + `Pool::scale()` + `for empty in [false, true]` — чинит `E_INVALIDARG` при `VICTORY_TEXTURE_BLOCK_MB < 64` и убирает ~1 ГБ раздувания пула.
6. **Баг парсинга `VICTORY_HAIR=0` (`orig_update`: `pipeline.rs:150`)**
   - Сейчас `var_os("VICTORY_HAIR").is_some()` включает волосы даже при `VICTORY_HAIR=0`. Починить парсинг и выровнять дефолт.
7. **27-секундный ядерный дедлок `XMemVirtualAlloc` + VA-резервирования (`victory-nvidia-repo` + `foxhound`: `xmem.rs`, `upload.rs`, `main.rs`)**
   - `VICTORY_XMEM_OWN_SEARCH` (поиск свободного VA через `VirtualQueryEx` вместо `MiFindEmptyAddressRange` при тёплом кэше) + `reserve_title_spare` (8 GiB >4G + 512 MiB <4G) + `upload::reserve_space` (2 GiB в `[4G, 2^37)`) + backoff-мьютекс в `upload.rs`. Убирает зависания старта и краши `"XMemVirtualAlloc refused"` / `"Failed to allocate upload buffer"` с FG.
8. **Залипание DLSS-G на 14 FPS (`foxhound`: `host.rs`, `VICTORY_COMPOSER_ASIDE`)**
   - Вынос компиляции 2-plane composer PSO с present-потока в фон (иначе DLSS-G залипал на 67 ms present до конца сессии).
9. **Гонки/UAF в HLE и загрузчике (`victory-nvidia-repo` + `foxhound` + `orig_update`)**
   - `xasync.rs` / `lifecycle.rs`: `Condvar`-ожидание активных колбэков при unregister;
   - `dsp.rs`: исправление data race в `XDspSubmitCommand`;
   - `console_insn.rs`: `VICTORY_PATCH_CLWB` (in-place патч `clwb` в NOP для CPU без CLWB!) + `patch_lock` от многопоточного `0xc000001d`;
   - `host.rs`: guard от бесконечного цикла в `relay_wait`;
   - `object.rs` + `resource.rs`: `VICTORY_ALIAS_PIN` (side keep-alive без искажения COM refcount);
   - `victory-loader/src/{publish,windows}.rs` + `victory-pipeline/src/cache.rs`: фикс rename-race на Windows при параллельной публикации кэша и защита от path traversal.

### 1.2. Портативность на любую другую машину (Win10/Win11, 4–16 ГБ VRAM, 16–32 ГБ RAM, AMD/Intel/NVIDIA)
10. **Динамический Agility SDK (`foxhound`: `apps/victory/src/agility.rs`, `build.rs`)**
    - Delay-load `d3d12.dll` + автоопределение версии `D3D12Core.dll` (один exe работает и на Win10 с `D3D12\`, и на Win11 без `D3D12\`).
11. **Контроль DXGI Shared GPU Memory и роста pagefile (`orig_update` + `foxhound`: `residency.rs`, `pool.rs`, `resource.rs`)**
    - `VICTORY_SHARED_PRESSURE` (защита от 50% RAM лимита Shared GPU Memory → нет `E_OUTOFMEMORY` на 16–24 ГБ ПК);
    - `VICTORY_COMMIT_GROWTH` (учёт расширяемого pagefile → нет ложного pressure на 32–64 ГБ ПК);
    - `fetchmem.rs` (`VICTORY_FETCH_STEPDOWN`: `16M→1M→64K` + нефатальный skip + retry в `read_back_buffer`);
    - `library.rs`: fallible `try_reserve_exact` в `serialise()` + `VICTORY_LIBRARY_REBUILD` (компактификация `host-pipelines`) + `VICTORY_DROP_DXIL=1` (−585 MB RAM) + `VICTORY_PIPELINE_JOURNAL=1` (авто-блеклист шейдеров, крашащих драйвер) + `made_for()` (`known.rs`);
    - `host.rs`: `VICTORY_ALLOCATOR_TRIM=1` (−2.3 ГБ RAM в длинных сессиях) + `vram_keep` (2/1/3 GiB headroom на 24–32 ГБ GPU);
    - `pool.rs` + `resource.rs` + `shadow.rs`: best-fit аллокатор + `resting_bytes` + `VICTORY_FILL_FREE_PIECES` + `VICTORY_SMALL_WHEN_FULL` (256 KiB mip-tail вместо чёрных текстур при полной VRAM) + `VICTORY_ROOM_REAL` + `VICTORY_TEXTURES_IN_PC`/`BACK` + `VICTORY_CARD_BUFFERS_OVER_LINE` + полы пулов под давлением (`SNAPSHOT_POOL_MB`, `LIST_UPLOAD_FLOOR`, `SPARE_WARM_MB`).
12. **Совместимость с AMD GPU и многопроцессным прогревом (`orig_update` + `foxhound`)**
    - `old_amd()` (`indirect.rs` + `host.rs` + `shadow.rs`): автоотключение relay на AMD RDNA 2 и старше под Windows (фикс TDR через 1–2 мин);
    - `warm.rs`: лимит `<= 8` процессов при прогреве (AMD драйвер выбрасывает кэш при >10 процессах);
    - `VICTORY_RESIDENCY_PRIORITY_MIN_GB=24`: гейт приоритета резиденси по объёму RAM (чтобы не ловить 9-сек TDR на 8 ГБ/16 ГБ ноутбуках).

---

## Волна 2 — Главные CPU / GPU / I/O ускорения *(без пересборки кэша шейдеров!)*

| # | Оптимизация | Источник | Файлы | Ожидаемый эффект | Сложность / риск |
|---|---|---|---|---|---|
| 1 | **`VICTORY_PLACED_WAIT=Narrow`** (точечный wait только за пишущим flight) | `foxhound` | `host/card_steps.rs`, `host.rs` | **До −12 ms/кадр** на сабмите в тяжёлых сценах | Низкая–средняя / низкий |
| 2 | **`VICTORY_RAW_KEYS`** (Raw Input вместо 30 000/с `GetAsyncKeyState`) | `orig_update` | `victory-hle/src/modules/gameinput.rs` | **−0.4 целого ядра CPU** на любой Windows | Низкая / очень низкий |
| 3 | **`kept_raw: Box<[AtomicUsize]>`** (lock-free fast-path перед per-slot `Mutex`) | `orig_update` | `descriptor/host.rs` | Снимает десятки тысяч `Mutex::lock` в `mk_lhit` (34.8 ms) и `roots` (18.5 ms) | Тривиальная (~25 строк) / очень низкий |
| 4 | **`BarScratch` TLS reuse** в `replay_narrow_barrier_groups` | `victory-nvidia-repo` | `list.rs` | Убирает ~3 000+ аллокаций `Vec`/кадр внутри `VICTORY_THIN` | Тривиальная / очень низкий |
| 5 | **`VICTORY_SMALL_COPY=1024`** SSE2 быстрые копии `<1 КБ` | `victory-nvidia-repo` | `safecopy.rs` | 3–4× быстрее `rep movsb` на Ryzen для мелких копий | Тривиальная / очень низкий |
| 6 | **`VICTORY_UNIFIED_BACK`** (copy-back по классам памяти XMem + `UNIFIED_ALIAS=1`) | `victory-nvidia-repo` | `shadow.rs`, `xmem.rs` | **−5%…−8% времени кадра** на RTX 5090 (убирает ~650 мелких WC compare/кадр) | Средняя / низкий (opt-in) |
| 7 | **`VICTORY_ALIAS_VIEW=1`** (`ID3D12Device10` Relaxed Format Casting) | `orig_update` | `resource.rs`, `descriptor/host.rs`, `draw.rs` | **~−3.8 ms GPU** (убирает ~75 tex→buf→tex алиас-копий/кадр) | Средняя / низкий (opt-in) |
| 8 | **`VICTORY_LAND_CAPTURE=1`** (захват 64 KiB кусков прямо в `CARD_COMPARE`) | `victory-nvidia-repo` | `host.rs` | Убирает 2-й GPU fetch round-trip *(проверить стыковку с `CARD_COMPARE_BATCH`)* | Средняя / средний (opt-in) |
| 9 | **`VICTORY_BVH_STUB=1`** (заглушка `XboxBvhBuilder.dll` при RT=off) | `foxhound` | `victory-hle/src/modules/xboxbvh.rs` | **−320…357 пустых диспатчей/кадр** + экономия upload-буферов | Низкая / низкий |
| 10 | **Апгрейд `watch.rs` под `asking = 20–22 ms`:** `VICTORY_REFUSED_KEEP` + `stream_written` + QPC-free `wait_open_done` + `VICTORY_ASK_NEAR` (512 KiB) + multi-reservation fallback | `victory-nvidia-repo` + `foxhound` + `orig_update` | `watch.rs`, `xmem.rs` | **−2.6+ ms ядра/кадр** + меньше срывов `VirtualProtect` на стриминге *(сохраняя наши `4 / 64 MiB / 8`!)* | Средняя / низкий |
| 11 | **Ускорение `land.rs`, `shadow.rs`, `host/send.rs`, `host.rs`:** `CardLanding`/`BackLanding`/`land::Batch` + `VICTORY_RANGE_MEMO` (64 слота) + `MERGE_STRIPES=64` + `RootCbv::Scratch` + flattened `PlanBuffers` + `VICTORY_SEND_KEEP_SECONDS=10` + фоновый `let_go` + `KEPT_TOUCHES` + zero-clone `card_take` + `scoped_uav_barriers` в `card_steps` | `orig_update` + `victory-nvidia-repo` | `land.rs`, `shadow.rs`, `host/send.rs`, `host.rs`, `host/card_steps.rs` | Минус аллокации/локи в `copies` (11.6 ms), `copying back` (6.6 ms), минус 71–98 ms спайки на 32 ГБ RAM | Средняя / низкий |
| 12 | **Ускорение текстур и readback:** `VICTORY_TEXTURE_TURN_MAX=64` (откат скана 12→3 ms) + `SEEDS` `RwLock` + `THIN_SEEN_FIRST` + `ONE_QUERY` + `texback` (`READBACK_LATEST`/`POOL`/`REGION`/`FULL_OVERWRITE`) + `VICTORY_SLOT_EVICT_ASIDE` (вынос 28–104 ms/s эвикшена с сабмита) + `VICTORY_LAZY_TWINS=1` | `foxhound` + `victory-nvidia-repo` | `texture.rs`, `texback.rs`, `resource.rs`, `descriptor/host.rs` | Минус ~9 ms CPU текстур + убирает статтеры эвикшена | Средняя / низкий |
| 13 | **BCPack + I/O + Audio:** **AVX2 BCPack + BC7 history-wrap fix** (`foxhound`) + **BC2 + rANS scheduler 1076/1076 goldens** (`victory-nvidia-repo`) + `XorAxes` LUT (`victory-formats/src/texture.rs`) + **`FILE_SHARE_READ\|WRITE\|DELETE`** в `dstorage.rs` + `VICTORY_FILE_BUFFERED` (`files.rs`) + `VICTORY_XMA_PRIORITY=2` (`audio.rs`) | все 3 ветки | `victory-formats/*`, `dstorage.rs`, `files.rs`, `audio.rs` | Реальный параллельный DirectStorage I/O, намного быстрее загрузка/стриминг, без треска звука и BC1/BC2/BC4-артефактов | Низкая–средняя / очень низкий |
| 14 | **Потоки и тонкие списки:** `VICTORY_THIN_VIEWS`/`LOOKUPS`/`QUIET_WRITES`/`TABLE_DEDUPE` + `VICTORY_OWN_CPUS=auto` (dual-CCD Ryzen) + `VICTORY_TITLE_SLOW_SPREAD=1` (hybrid/dual-CCD) + **наши собственные из лога AN**: `s.base_gpu()` в `raw_view_cached` (без COM-вызова), кэш `title_pso -> Arc<HostPipeline>` в `draw::State`, шаринг/кольцевой сброс `ListViews` против `mk_lmiss = 71.1 ms` | `foxhound` + `orig_update` + `victory-nvidia-repo` + AN | `descriptor.rs`, `descriptor/host.rs`, `draw.rs`, `cores.rs`, `kernel.rs` | Прицельно снижает `VICTORY_THIN` (`257–289 ms`, `max list 35 ms`) | Средняя / низкий |

---

## Волна 3 — Апскейлеры (FSR 3.1/4 + DLSS), FrameGen, визуальные фиксы и инфраструктура *(без пересборки кэша шейдеров)*

1. **AMD FSR 3.1 / 4 PC Upscaling + FSR 3 FrameGen (`foxhound`: `streamline/{fsr_upscale,fsr,stretch,fg_rect,gate}.rs`)**
   - Даёт апскейл и 2× Frame Generation на **любой видеокарте** (AMD, Intel, RTX 20/30/40/50) + автоматическое определение чёрных полос катсцен (`fg_rect.rs`), гейт минимального FPS (`VICTORY_FRAMEGEN_MIN_FPS`) и безопасный bilinear fallback (`stretch.rs`).
2. **Усиление DLSS (`foxhound` + `victory-nvidia-repo`: `streamline/*`)**
   - `pick_mode` `standard_size` fallback (фикс чёрного экрана при оверрайдах NVIDIA App);
   - `VICTORY_DLSS_SHED` (постепенное снижение VRAM-лимита до 2 ГБ при DLSS OOM);
   - `VICTORY_FRAMEGEN_RESERVE_MB` (256–512 MiB резерв под FG);
   - `VICTORY_FRAMEGEN_FRAMES` `2..=6` (RTX 50 MFG до 6×) + `VICTORY_FRAMEGEN_SNAPSHOT=1`.
3. **Визуальные фиксы (`foxhound` + `orig_update` + `victory-nvidia-repo`)**
   - `ambient.rs`: `MISS_DEPTH` (фикс светлого зерна на полах/стекле в интерьерах), фильтр неон-зелёного, `AMBIENT_CLEAN=1` (убирает 16×16 мозаику на лицах/волосах <100 м);
   - `descriptor/host.rs`: `NEUTRAL_ALPHA=0x7F` (листва/заборы без серых прямоугольников), `NEUTRAL_ALL_KINDS`, `NEUTRAL_PENDING`, `GONE_NEUTRAL`, `PARTLY_CLAMP`, `RAW_VIEW_CLAMP`, `REMAP_KEEP`, `VIEW_REPOINT`, фикс `Spans::note` для LUT `<4 KiB`, `VICTORY_LIST_TWINS*` (unaligned twins в `ListViews`, включая tree culling);
   - `indirect.rs`: `MESH_ONE_DIM` (`(n,0,0)→(n,1,1)`);
   - `fidelityfx.rs`: Halton 2/3 jitter fallback для 1440p/ultrawide;
   - `display.rs`: `VICTORY_FIT_BARS`, 16:10, 3440×1440 ultrawide.
4. **Инфраструктура, бенчмарки, управление и лаунчер**
   - `victory-gpu/build.rs` + `lockfile.rs` + `shader_sources.rs`: хэш `Cargo.lock` только по зависимостям `victory-shader` (изменения в других крейтах больше никогда не сломают кэш шейдеров!) + build-time прекомпиляция всех внутренних HLSL;
   - `VICTORY_INPUT_RECORD` / `VICTORY_INPUT_REPLAY` (`victory-nvidia-repo`) — детерминированный повтор ввода для точных A/B-замеров FPS;
   - `gameinput/hid.rs` (DualShock 4 / DualSense по USB/BT) + `lifecycle.rs` (`KEEP_AWAKE`, `DPI_AWARE`);
   - Обновление `apps/victory-launcher` (пресеты под 4/8/16+ ГБ VRAM, AMD RDNA 2/3/4 с правилом `PORT_CONSTANTS` для `<=16` vs `>16` потоков, Intel, NVIDIA, переключатели FSR Upscale / FSR FG / DLSS).

---

## Волна 4 — Опциональные тяжёлые/экспериментальные оптимизации *(без пересборки кэша, строго opt-in)*

- `pooled.rs` (`VICTORY_BUFFER_POOL=1`, `foxhound`) — пул мелких shared/UAV буферов (ускорил сабмит 38.4→25.8 ms в upstream; следить за VRAM на 6–8 ГБ картах).
- `tilepool.rs` (`VICTORY_WINDOWS_TILED=1`, `foxhound`) — Tier 2 reserved-буферы с 64 KiB тайлами для окон (экономит гигабайты RAM/ReBAR VRAM).
- `gpudetile.rs` (`VICTORY_GPU_DETILE=1`, `victory-nvidia-repo`) — GPU compute detile с широкими `Load4`/`Store4`.
- `present_aside.rs` (`VICTORY_PRESENT_ASIDE=1`) и `aside.rs` (`VICTORY_HEAP_TEXTURES_ASIDE=1`, `foxhound`).
- `watch.rs` `VICTORY_GUARD_PAGES=1` (`foxhound`) и `VICTORY_GUARD_LATER=1` (`orig_update`).
- `query.rs` (`VICTORY_QUERIES=1`) — реальные GPU occlusion queries.
- `fileback.rs` (`VICTORY_CARD_CPU_FILE=1`) и `inplace.rs` (`VICTORY_INPLACE=3`, `victory-nvidia-repo`) — для систем с малым объёмом RAM.

---

## Волна 5 — Единый релиз `crates/victory-shader` *(требует 1 разовый прогрев кэша 25 789 шейдеров!)*

> **Когда имеет смысл:** если на новой машине другая GPU/драйвер (кэш драйвера всё равно пересоберётся) или когда соберёмся делать единый крупный прорыв по GPU. Все пункты ниже нужно заливать **одним пакетом**, чтобы прогревать кэш ровно один раз.

### Волна 5A — Проверенные GPU-прорывы и фиксы компилятора (средний объём, высокий эффект)
1. **`SLOT_CODE_TABLE = t250` Root SRV (`orig_update`)** — переносит таблицы волос/тумана из `SPIR-V Private` в общий upload-буфер: **экономит до 4.3 ГБ утёкшей per-thread VRAM на NVIDIA!**
2. **`VICTORY_HOST_FLOAT` (`foxhound`)** — нативные DXIL `FMax`/`FMin`/med3/legacy-mul на NVIDIA (bit-exact): **−8…10 мс GPU** в тяжёлом освещении!
3. **`UNFOLDED_BY_DEFAULT` для `ptfx_CS_lightAtlas_Sprite` / `_Trail` (`victory-nvidia-repo`)** — снимает VGPR-spill (>255 VGPR → local memory) и провалы **13–124 мс GPU** в помещениях!
4. **Апгрейд DXIL-оптимизатора `opt.rs` (`victory-nvidia-repo`)** — backward guarded-demand `FOLD`, constant-branch CFG pruning, trampoline threading, single-predecessor coalescing + `VICTORY_INT_NATIVE` (`foxhound`).
5. **Фиксы крашей компилятора и картинки:**
   - `VICTORY_ATOMIC_SUB_LOOP` (`foxhound`) — фикс NVIDIA `E_OUTOFMEMORY` на LDS atomic sub;
   - `amdxc64.dll` block-split фикс на `getDimensions` (`orig_update`) — фикс краша компилятора на AMD RDNA 4;
   - `VICTORY_LDS_LOCKSTEP` + `SLOT_WAVE_SCRATCH = u251` (`orig_update`) — трансляция 32 KiB LDS wave64-шейдеров;
   - Фикс сетки белых точек в тенях при RT=off (`CS_RaytraceShadows_*`, `victory-nvidia-repo`/`foxhound`);
   - `lower/cube_array.rs` (589 строк, куб-массивы), `UavOrder` (deadlock-free cross-half UAV-барьеры), `lower/buffer_store.rs` (partial-channel typed UAV stores), `trips.rs` (освобождение constant-trip циклов от лимита итераций), `lds.rs` (thread-private LDS), `VICTORY_NULL_VIEW`, `VICTORY_USER_NODE`, `VICTORY_FAULT_NOTES_WAVE`, 4 семантических фикса wave64/32 (PR #479, 1199/1199 oracle).

### Волна 5B — Полный Hardware DXR 1.1 Ray Tracing (`VICTORY_HW_RT=1`, отдельный крупный этап)
- Брать из **`victory-nvidia-repo`** (`hwrt.rs` 4 818 строк + `rayquery.rs` 7 590 строк + `xboxbvh.rs` — уже рабочий RT на RT-ядрах: 46 ms vs 70 ms software BVH в 1440p Series X; в `foxhound` HWRT пока на ранней стадии P0/P1). Требует отдельной серьёзной валидации на RT-видеокарте.

---

## Что сознательно НЕ переносим (ловушки и лишнее)

- **Внешние title-профили из `foxhound`** (`crates/victory-profile`, `title_profile.rs`, удаление таблиц/патчей из кода) — это DMCA-рефакторинг, без внешнего файла профиля сломает BCPack, ambient, bakes и патчи.
- **C# лаунчер `launcher/Launcher.cs`** — у нас свой нативный Rust-лаунчер `apps/victory-launcher`.
- **`VICTORY_SLOTS_BITMAP=1` и `VICTORY_ALIAS_TARGETS=1`** (`victory-nvidia-repo`) — вызывают блочные/прозрачные артефакты на персонажах (сами авторы выключили по умолчанию).
- **Хардкод `C:\Whiplash\...` из `Play-VIctory-4GB.cmd`** (`orig_update`) и **`last-run-rt-stamps.log` (10.9 МБ)** из `foxhound`.
- **Возврат `VICTORY_PORT_CONSTANTS=1` на NVIDIA/быстрых CPU** (по `findings.md` тормозит GPU), `VICTORY_WC_BAR=1` (мерцание/артефакты лиц), `VICTORY_SEND_CHANGED=1`, `MAX_VIEW_BUCKETS=8 / SPREAD_CHUNK=32 MiB / UNDER_THREADS=12`.
