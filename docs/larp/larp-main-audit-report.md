# Аудит `larp-main` на предмет апгрейдов для форка `windows10`

- **Дата:** 2026-12-09
- **Наша база:** `c:\work\git\my-repos\fox`, ветка `windows10`, `HEAD = e8b3b84` («feat: add Windows 10 megapack launcher and GPU optimizations», поверх `04cf5c8` = Пакет AN).
  Рабочее дерево **чистое**: Мега-пак Волн 1–4 + 5A уже закоммичен в `e8b3b84` (в задании он описан как незакоммиченный — фактически это коммит `e8b3b84`; сравнение велось именно с файлами на диске).
  Незакоммичены только `docs/agent-brief-larp-main-audit.md` и сама папка `larp-main/` (untracked).
- **Анализируемый форк:** `larp-main/` (LarpCity, `github.com/larpcity/larp`), **без `.git`** — история недоступна, происхождение восстановлено по коду и докам.
- **Статус отчёта:** только аналитика. Исходники нашего проекта и `larp-main/` **не изменялись**, `git checkout` / `commit` не выполнялись.
- **Целевое железо:** приоритет №1 — RTX 4080 Super 16 GB (Ada) + Ryzen 7 7800X3D 8C/16T single CCD + 64 GB DDR5-6000, Win10 22H2 (WDDM 2.7) + Agility SDK 620. Приоритет №2 — RTX 5090 32 GB (Blackwell) + Ryzen 9 9950X 16C/32T dual CCD.

> **Важно о достоверности цифр.** Живых прогонов не было (тестовая карта 5090 физически повреждена). Все «ожидаемые эффекты» ниже — либо **измерения, опубликованные самим `larp-main`** (помечены «замер larp»), либо **инженерная оценка** по механизму (помечена «оценка»). Ни одна цифра не является нашим замером.

---

## 1. Идентификация `larp-main`

### 1.1. Происхождение и ревизия

| Факт | Подтверждение |
|---|---|
| Это **LarpCity** — самостоятельный форк VIctory (Marvisak), стартовавший от **CNF `larp` commit `1c2a608`** | `larp-main/README.md:7-9, 38-43, 166-169`; ветка `stock-original`, тег `v1c2a608-stock-original` |
| Дополнительные доноры: **Darner** (DualSense HID, `nv-profile`, HDR10, exposure, direct mouse camera, AMD `amdxc64` фиксы), **XCL** (поведенческий референс) | `README.md:168-169`; `descriptor/host/stripes.rs:5` («Adapted from Darner 710852a … based on ReVIctory 74ff043»); `watch.rs:566` («Ported from the Darner fork `DARNER_GUARD_HOT`, commit de5c6f678»); `host.rs:1181` («Ported from Kelvaroq's 0091 host RAM floor»); `dstorage.rs:238` (`DARNER_DSTORAGE_STAGING_MB`) |
| Версия дерева: README описывает «Up to v1.1.11 / v1.1.11-amd», но `docs/releases.md:3` уже ссылается на **v1.2.4**, а README — на релиз **`v2026.12.05-enhanced-v5`** | дерево **новее v1.1.11**, ориентировочно начало декабря 2026 — т.е. **современно нашему Мега-паку**, а не старше его |
| Лицензия GPL-3.0-or-later, edition 2024, rust-version 1.88, resolver 3 | `larp-main/Cargo.toml:2-10` |

### 1.2. Главное: это **параллельная линия**, а не потомок `windows10`

Проверено двумя независимыми способами:

1. **Побайтовое сравнение всех `.rs`** (283 файла у нас в `crates/`+`apps/`, 315 у `larp-main`): совпадают **ровно 2 файла** —
   `crates/larp-gpu/src/console.rs` ≡ `crates/victory-gpu/src/console.rs` и
   `crates/larp-formats/src/xma/tables.rs` ≡ `crates/victory-formats/src/xma/tables.rs`.
2. **Поиск наших уникальных маркеров** по всему `larp-main/crates` + `apps`: **0 совпадений** для
   `MAX_VIEW_BUCKETS`, `SPREAD_CHUNK`, `ListViews`, `kept_raw`, `view_gen`, `SharedTables`, `CbvStage`, `BarScratch`, `CARD_COMPARE_BATCH`, `ASK_SPREAD`, `ASK_NEAR`, `REFUSED_KEEP`, `victory-submit`, `victory-thin`, `mk_lmiss`, `tbl_hit`, `sync_bake`.
   Прямое признание в коде: `larp-main/crates/larp-hle/src/modules/bink.rs:27` — *«the `VICTORY_` switches renamed `LARP_` for this tree»*.

**Следствия для методики портирования:**
- `larp-main` **не содержит ни одного** нашего Win10-пакета A–AN и ни одной Волны 1–5A. Прямой `diff` бесполезен — добывать нужно **пофичево**, читая механизм и перенося его в нашу архитектуру.
- Архитектуры **разошлись структурно**, а не только по именам:

| Подсистема | `larp-main` | наш `windows10` |
|---|---|---|
| дескрипторы | `descriptor/host.rs` 239 KB + отдельный `descriptor/stage.rs` 120 KB + `descriptor/host/stripes.rs` | `descriptor/host.rs` 446 KB (монолит) + `host/repoint.rs` |
| списки/сабмит | `list.rs` 129 KB, `queue.rs` 78 KB + `queues.rs` 22 KB, `host.rs` 880 KB | `list.rs` 200 KB + `list/thin.rs` 55 KB, `queue.rs` 56 KB + `queue/behind.rs` 55 KB, `host.rs` 811 KB |
| draw | `draw.rs` 354 KB | `draw.rs` 376 KB |
| indirect | `indirect.rs` 49 KB | `indirect.rs` 207 KB + `batch/merge/bench` |
| стриминг | `watch.rs` 102 KB + `askwhy.rs` 39 KB + `pickwatch.rs` | `watch.rs` 412 KB + `popwatch.rs` |
| текстуры | `mips.rs` 112 KB + `texevents.rs` 212 KB + `texheap/texlevels` | `texture.rs` 199 KB + `texture/ahead.rs` + `texback.rs` |
| RT | `rt.rs` 234 KB (**хостовые TLAS/BLAS**) + `bvh.rs` 18 KB | `dxr.rs` 27 KB + `port_rt.rs` 13 KB + `victory-shader/bvh.rs` 32 KB (CPU-оракул) |

- **Enhanced Barriers у `larp-main` есть** (`barriers.rs` 73 KB, `D3D12_TEXTURE_BARRIER`/`D3D12_GLOBAL_BARRIER`/`ID3D12GraphicsCommandList7`), но **наших «Narrow»-вариантов нет** (0 хитов `NARROW_` в GPU-коде). По этой оси **мы впереди** — наши `VICTORY_NARROW_*` нельзя ломать.

### 1.3. Уникальные подсистемы `larp-main`, которых у нас нет вообще

| Подсистема | Путь | Объём |
|---|---|---|
| Tracy-интеграция | `crates/larp-tracy/src/lib.rs` | 16 KB (feature-gated, zero-cost) |
| Replacement-шейдеры | `shaders/replace/` (117 HLSL + `.views`/`.interface` + `README.md` 22 KB + `view_heap_layout.hlsli` + `trace_shadow_rays.hlsli`) | ~30 MB |
| Механизм подмены | `crates/larp-gpu/src/shader_replace.rs` | 64 KB |
| NVIDIA Aftermath | `crates/larp-gpu/src/aftermath.rs` | 17.6 KB |
| NVAPI CPU-Visible VRAM | `crates/larp-gpu/src/nvapi.rs` | 10.6 KB |
| Хостовый HW RT (TLAS/BLAS) | `crates/larp-gpu/src/rt.rs` + `bvh.rs` | 234 + 18 KB |
| Inline ray query в трансляторе | `larp-shader/src/emit/rayquery.rs` + `emit/sites/plan.rs` + `emit/sites/table.rs` | 26 + 108 + 82 KB |
| Байтовые offset-вьюхи (`ID3D12Device15`) | `crates/larp-gpu/src/byteviews.rs` | 7.4 KB |
| Инструменты | `tools/descriptor_locks.rs`, `tools/frame-report/`, `tools/measure/`, `tools/audio-tests/`, `tools/pr-groups/` | 4 + 17 + 85 + 5 + 21 KB |
| F10-меню / overlay / i18n | `larp-hle/src/settings/*`, `larp-gpu/src/overlay/*`, `larp-game/src/prompts/*`, `locales/` (11 языков) | ~400 KB |
| Прочее GPU | `mvfg.rs` (свой FG на любой карте), `slfg.rs`+`slfg/abi.rs` (Streamline-бэкенд), `reflex.rs`, `mfg.rs`, `hdr.rs`, `hudless.rs`, `sparse.rs`, `pager.rs`, `regions.rs`, `cardzones.rs`, `bufobj.rs`, `heapfeed.rs`, `passrec.rs`, `pix/` | ~600 KB |

**Наши уникальные подсистемы, которых нет у `larp-main`** (не потерять при портировании): `replay/` (record/play/snap/wire/diverge — 480 KB), `timeline/` (102 KB), `cardmeter.rs`, `inplace.rs`, `tilepool.rs`, `gpudetile.rs`, `ambient.rs`, `pairmiss.rs`, `port*.rs`, `pooled.rs`, `ahead.rs`, `texback.rs`, `land.rs`, `host/upq.rs`, `dxr.rs`, `fetchmem.rs`, `cores.rs`, `popwatch.rs`, `faultbook.rs`, `host/card_steps.rs`.

---

## 2. Уже есть у нас (дедупликация — НЕ портировать повторно)

Проверено поиском по нашему дереву, а не только по докам Мега-пака.

| Фича `larp-main` | Наш эквивалент (подтверждено) |
|---|---|
| `LARP_OWNERLESS_VIEWS` (cap `1<<20`, `descriptor.rs:802-820`) | **`VICTORY_OWNERLESS_VIEWS`**, `crates/victory-gpu/src/descriptor.rs:1275-1284`, дефолт **тоже `1<<20`**, `Views::ownerless: VecDeque<(u32,u32)>` (:1232). Утечка 16.7 GB/70 мин у нас уже закрыта. |
| `LARP_HOST_FLOAT` bitmask + `host_float_bits()` в ключе кэша | `VICTORY_HOST_FLOAT` в `KEYED` (`shader_cache.rs:666`), `HOST_FLOAT_ALL` ON на NVIDIA через `set_host_nvidia` (Волна 5A) |
| `LARP_D3D12_DRED` (auto-breadcrumbs + page faults) | **`VICTORY_D3D12_DRED`** — у нас **богаче**: режимы `light` / `faults` (`host.rs:2432-2461`), `SetAutoBreadcrumbsEnablement`/`SetPageFaultEnablement` (`host.rs:1323-1325`), `book.rs`, faulting address + allocations (`host.rs:9948`) |
| `LARP_CAPTURE_WORLD` / `LARP_CAPTURE_WORLD_EVERY` | **`VICTORY_CAPTURE_WORLD`** + `VICTORY_CAPTURE_WORLD_ALSO` + `VICTORY_CAPTURE_FRAMES` (`capture.rs:19-120`) |
| `LARP_FG_HUDLESS` | **`VICTORY_FRAMEGEN_HUDLESS`** (`streamline/fsr.rs:586-587`), `BUFFER_HUDLESS_COLOR` (`streamline/abi.rs:70`) |
| `LARP_DLSS_PRESET` | **`VICTORY_DLSS_PRESET`** (`streamline.rs:13,134-136`, `plan::preset`) — наш набор `default,e,f,j,k,l,m` уже покрывает transformer-модели |
| `LARP_REFLEX` | Reflex у нас есть (`streamline.rs:332` «Whether Reflex paces this process») |
| Agility SDK 620 + автоопределение версии `D3D12Core.dll` | `apps/victory/src/agility.rs` (`STAGED_DEFAULT=620`, `agility_version()` из `VS_FIXEDFILEINFO`, `cargo xtask agility`) — **динамический, как у larp** |
| `LARP_SHADER_OPT` bitmask | `VICTORY_SHADER_OPT` (Пакет R, `OPT=447`) |
| `LARP_PIPELINE_CACHE_DIR`, per-adapter/driver/PIX blob scoping (PR #376) | `pipeline/library.rs`, `pipeline/known.rs`, `lockfile.rs` (хэш `Cargo.lock` только по зависимостям `victory-shader`) |
| `LARP_KEEP_GRAPHICS_PIPELINES` (64 GB+ RAM) | `VICTORY_LIBRARY_REBUILD`, `VICTORY_DROP_DXIL=1`, `pipeline/library.rs` |
| AMD `old_amd()` relay-off, `warm.rs <= 8` процессов | Волна 1 (`indirect.rs`/`host.rs`/`shadow.rs`, `apps/victory/src/warm.rs`) |
| `LARP_RESIDENCY_PRIORITY_MIN_GB`-подобный гейт | `VICTORY_RESIDENCY_PRIORITY_MIN_GB=24` (`host.rs:479-483`) — **но см. находку A2: модель приоритетов у нас принципиально беднее** |
| Raw Input / DualSense HID | `VICTORY_RAW_KEYS`, `gameinput/hid.rs` (Волна 2) |
| `VICTORY_PATCH_CLWB`, `patch_lock`, `publish_staging` rename-race, path-traversal guard | Волна 1 (`console_insn.rs`, `victory-loader/{publish,windows}.rs`, `victory-pipeline/cache.rs`) |
| BC2 + rANS + AVX2 `fast_rounds_avx2` + BC7 history-wrap | Волна 2, 1076/1076 goldens |
| `LARP_DSTORAGE_WORKERS` RAM-aware | `VICTORY_*` потоки + `dstorage` `FILE_SHARE_READ\|WRITE\|DELETE` (Волна 2) — **но staging-override и submit-bench у нас нет, см. B15** |
| `LARP_MEMORY_ORPHANS`-подобное освобождение | `forget_resource` амортизированный 1/256, `let_go_idle`, `retire_resource_batched` (Пакет AN) — **но idle-frame-эвикшен орфанов у нас нет, см. B9** |

---

## 3. Топ-находки для апгрейда

### ВОЛНА A — низкий риск, высокий ROI (брать в первую очередь)

---

#### A1. NVAPI CPU-Visible VRAM (CVV) — **главная Win10-находка аудита**

- **Источник:** `larp-main/crates/larp-gpu/src/nvapi.rs:1-253` (весь файл, самодостаточный).
  Ключевые символы: `ID_INITIALIZE=0x0150_E828`, `ID_QUERY_CPU_VISIBLE_VIDMEM=0x2632_2BC3`, `ID_CREATE_HEAP2=0x924B_E9D6` (:27-29); `NV_D3D12_HEAP_FLAG_CPUVISIBLE_VIDMEM=1` (:32); `MIN_EXPANDED_BAR_BYTES = 256<<20` (:36); `has_expanded_bar()` (:150); `cpu_visible_vidmem()` (:156); `create_cpu_visible_heap()` (:183); `NvHeapParams`/`NV_HEAP_PARAMS_VER1=0x0001_0008` (:68-78, с `const _: () = assert!` на layout).
  Настройка-образец: `larp-main/crates/larp-game/src/settings.rs:443-451`.
- **Куда к нам:** `crates/victory-gpu/src/host.rs:15844-15862` (`mapped_card_memory`) и `:15867+` (`mapped_card_buffer`); далее все потребители — `crates/victory-gpu/src/tilepool.rs:116-187`, `crates/victory-gpu/src/shadow.rs:774, 3946`. Новый файл `crates/victory-gpu/src/nvapi.rs`.
- **Механизм (почему это критично именно для нас):**
  `D3D12_FEATURE_DATA_D3D12_OPTIONS16::GPUUploadHeapSupported` требует **WDDM 3.2 (Win11 24H2)** на Ampere+ и **всегда false на Turing**. Наша `mapped_card_memory()` (`host.rs:15858`) возвращает `ok && options.GPUUploadHeapSupported.as_bool()` → **на Win10 22H2 (WDDM 2.7) + RTX 4080 Super она возвращает `false`**, и `mapped_card_buffer()` (:15868) сразу даёт `None`.
  То есть **весь наш путь «буфер в VRAM, который мапит CPU» (`tilepool`, `shadow` GPU_UPLOAD, `VICTORY_WINDOWS_TILED`) на основной тестовой машине мёртв**.
  larp обходит это через `NvAPI_D3D12_CreateHeap2` с `NV_D3D12_HEAP_FLAG_CPUVISIBLE_VIDMEM` (драйвер R465+): heap `CUSTOM` + `WRITE_COMBINE` + `MEMORY_POOL_L0` + `ALLOW_ONLY_BUFFERS`, что сохраняет UAV + `COMMON`. Гейт — `total > 256 MiB` (stock non-ReBAR RTX 20/30 рапортуют 200–256 MiB и не должны считаться ReBAR-классом). `nvapi64.dll` грузится из `System32` через `LoadLibraryExW(LOAD_LIBRARY_SEARCH_SYSTEM32)` + `nvapi_QueryInterface`, **только при opt-in**; при `off` DLL не грузится вовсе.
- **Ожидаемый эффект:** *оценка* — оживляет `VICTORY_WINDOWS_TILED` / `tilepool` / GPU_UPLOAD-тени на Win10: буферы остаются в VRAM вместо system-memory staging → меньше PCIe-копий в `copies` (11.6 ms) и `copying back` (6.6 ms), меньше давления на 16 GB VRAM и на shared GPU memory. На 5090/Win11 эффект нулевой (там `GPU_UPLOAD` и так работает) — фича строго для Win10-рига.
- **Риски:** ABI NVAPI (закрыт `const assert` на layout + проверку version); нужен **включённый ReBAR в BIOS** (иначе `total <= 256 MiB` → корректный no-op); WC-маппинг **нельзя читать** (правило уже зафиксировано в комментарии нашей `mapped_card_buffer`: «The CPU should only write it»); `E_NOTIMPL`/отсутствие DLL → мягкий fallback на текущее поведение. Не трогает `victory-shader` → **кэш 25 789 не инвалидируется**.
- **Флаг/откат:** `VICTORY_CVV=1` (opt-in, по умолчанию OFF, как у larp) + переключатель в GUI-лаунчере (вкладка Picture/VRAM, «применяется со следующего старта» — heap выбирается один раз при инициализации устройства). Автодетект: предлагать ON только если `VendorId==0x10de && !GPUUploadHeapSupported && has_expanded_bar`.
- **Вердикт: ВОЛНА A, приоритет №1.**

---

#### A2. Четырёхуровневые WDDM residency-приоритеты (вместо нашего «только HIGH»)

- **Источник:** `larp-main/crates/larp-gpu/src/residency.rs:1-331` (весь файл).
  `Priority::{Critical, Elevated, Low}` (:47-57); `PRIORITY_ELEVATED = 0x9000_0000` — середина между `NORMAL 0x7800_0000` и `HIGH 0xA001_0000` (:43); `for_texture_flags()` (:116-127) — классификация по `D3D12_RESOURCE_FLAGS` (`0x1` RT / `0x2` DS → Critical, `0x4` UAV → Elevated, иначе `None` = нетронутый NORMAL); `set_resource()` / `set_heap()` (:133-151); latch `SUPPORTED` при `E_NOTIMPL`/`E_NOINTERFACE` (:153-181); счётчики `COUNTS[4]` (:80); тесты на порядок приоритетов внутри гарантированного диапазона (:224-239) и живой GPU-тест (:256-330).
- **Куда к нам:** `crates/victory-gpu/src/host.rs:459-511` (`residency_priority`, `keep_on_card`, `PRIORITIZED`); новый модуль `crates/victory-gpu/src/residency_priority.rs` (наш `residency.rs` занят memory-pressure/commit/pagefile — не смешивать). Потребители: `pooled.rs:527`, `pool.rs`, `resource.rs`, `texture.rs`, `tilepool.rs`.
- **Механизм / чем отличается от нашего:**
  Наша `keep_on_card()` (`host.rs:498-508`) ставит **только `D3D12_RESIDENCY_PRIORITY_HIGH`** и только на выбранные объекты, а вся фича **гейтится объёмом системной RAM ≥ 24 GiB** (`host.rs:479-483`). Мы **никогда не понижаем** приоритет staging-памяти.
  larp строит иерархию: **Critical** (committed RT, depth-stencil + depth twins, FG/sharpening surfaces, card-local buffer heaps `heaps::Kind::Card`) → **Elevated** (committed UAV-текстуры, shader-writable card buffers, CPU-visible VRAM / CVV) → **нетронутый NORMAL** (read-only streamed/sampled текстуры) → **Low** (system-memory upload / read-back / shared staging heaps).
  Смысл: `VidMm` вытесняет **холодные streamed-текстуры и staging раньше горячих кадровых таргетов**. Плюс корректная работа с placed-ресурсами (приоритет ставится на **владеющий `ID3D12Heap`**, а не на placed — требование D3D12, :25-26), и `MAXIMUM` сознательно не используется (не гарантирован на всех системах).
- **Ожидаемый эффект:** *оценка* — меньше eviction-сталлов и меньше риска `device removed`/TDR при заполнении 16 GB VRAM на 4080 Super; на 5090 (32 GB) эффект меньше, но Low-приоритет staging уменьшает раздувание shared GPU memory. Прямо адресует наш инвариант «absence of priority-thrashing на 16 GB».
- **Риски:** низкие. Диапазон `LOW..=HIGH` гарантирован D3D12; при отсутствии `ID3D12Device1` — одноразовый info-лог и no-op. **Наш гейт `MIN_GB=24` стоит сохранить как дополнительный предохранитель** (или переопределить: гейт по **VRAM**, а не по RAM — исходная причина гейта была «16 GiB laptops do not lose the device», т.е. речь о VRAM/бюджете, а не о системной RAM; это отдельный баг-кандидат в нашем коде).
- **Флаг/откат:** `VICTORY_RESIDENCY_PRIORITY=0` (уже есть) + новый `VICTORY_RESIDENCY_TIERS=1` для включения иерархии; GUI-переключатель. Счётчики по тирам вывести в `cardmeter`/лог.
- **Вердикт: ВОЛНА A.**

---

#### A3. Пол по **свободной физической** RAM для новых host-копий (`LARP_HOST_RAM_FLOOR_MB`)

- **Источник:** `larp-main/crates/larp-gpu/src/host.rs:1179-1205` — `host_ram_floor_mb()`, `host_ram_floor_from()` (дефолт **768 MiB**, clamp `1<<26`), `host_ram_ok_for(avail, floor_mb)` (`floor==0` → всегда можно; `avail` неизвестен → считается «место есть»).
- **Куда к нам:** `crates/victory-gpu/src/residency.rs:415-437` (`limited_host_ram`, `small_host_ram`) + `crates/victory-gpu/src/shadow.rs` (создание card-side shadow) + `host.rs` (путь новых host-копий).
- **Механизм:** наши `limited_host_ram()` / `small_host_ram()` смотрят на **`ullTotalPhys`** (≤32 GiB / <24 GiB) — это *статическая* классификация машины. larp гейтит **текущую свободную физическую RAM**: ниже 768 MiB новые card-side shadow-копии не создаются, копии остаются на хосте. Комментарий фиксирует реальный инцидент: *«a run there died `E_OUTOFMEMORY` with commit still showing 1,682 MB free but only 147 MB of RAM resident — commit charge is not the resource that ran out»*. Upload'ы, возвращающие host-память, **не гейтятся никогда**.
- **Ожидаемый эффект:** *оценка* — устраняет класс крашей `E_OUTOFMEMORY` в длинных сессиях, когда commit ещё «свободен», а resident-память кончилась. Особенно актуально при 64 GB RAM + агрессивном `VICTORY_KEEP_*`/стриминге и при параллельной компиляции шейдеров (каждый worker ≈0.5 GB).
- **Риски:** очень низкие; это предохранитель, а не ускорение. `0` полностью отключает. Не трогает кэш шейдеров.
- **Флаг/откат:** `VICTORY_HOST_RAM_FLOOR_MB=768` (дефолт ON, как у larp) + GUI-поле.
- **Вердикт: ВОЛНА A.**

---

#### A4. `LARP_OPT_RELEASE_HELD` — non-blocking `release_held` + ограниченный COM-reaper

- **Источник:** `larp-main/crates/larp-gpu/src/host.rs:1620-1770`; флаг `perf_flags.rs:51-58`.
  `REAPER_BYTES: AtomicUsize` (:1627), `REAPER_BYTE_BUDGET = 64*1024*1024` (:1628), `reaper_tx()` (:1670), поток **`larp-reaper`** (:1676), offload при `opt_release_held() && batch_bytes <= BUDGET` (:1740-1758), немедленный offload уже завершённого (settled) объекта (:1763-1766).
- **Куда к нам:** `crates/victory-gpu/src/host.rs` (путь `release_held` / `RELEASING`), `crates/victory-gpu/src/queue.rs`, `object.rs`, `resource.rs`.
- **Механизм:** (1) спекулятивные `queue::release_held` **не конкурируют за `RELEASING`** — `try_lock` + передача через `RECHECK`; (2) завершённые release-only COM-объекты (upload-буферы, shadows) дропаются на **низкоприоритетном фоновом потоке** с жёстким бюджетом удержания **64 MiB** — при превышении батч дропается inline (защита от раздувания RAM).
- **Ожидаемый эффект:** *оценка* — снимает конкуренцию за `RELEASING` с сабмит-потока и убирает COM-`Release` (который может дёргать драйвер) с горячего пути `victory-submit`. Бьёт по `copies 11.6 ms` / `copying back 6.6 ms` и по спайкам сабмита. На 8C/16T 7800X3D (где ядер мало и каждый лишний лок дороже) эффект заметнее, чем на 32T.
- **Риски:** низкие-средние. Бюджет 64 MiB ограничивает удержание; нужен корректный учёт `REAPER_BYTES` при inline-fallback (в larp это сделано аккуратно, :1744-1758). Не трогает `victory-shader`.
- **Флаг/откат:** `VICTORY_OPT_RELEASE_HELD=0` для A/B (дефолт ON, как у larp) + GUI.
- **Вердикт: ВОЛНА A.**

---

#### A5. `LARP_OPT_LIST_REUSE` — быстрый `reset`/`recycle` командных списков

- **Источник:** `larp-main/crates/larp-gpu/src/list.rs:312-316` (`SPARE_STATES: Mutex<Vec<draw::State>>`, `spare_state()`), `:362-420` (`recycle(lists, ran)` с веткой `if crate::perf_flags::opt_list_reuse()` на :363, батчинг локов `SPARE_STATES`/`IDLE` на :390, :418); флаг `perf_flags.rs:45-48`.
- **Куда к нам:** `crates/victory-gpu/src/list.rs` — `HostList::reset`, `HostList::close`, recycle/`IDLE`; `crates/victory-gpu/src/draw.rs` (`State` clear).
- **Механизм:** пропуск избыточного `HostList::clear()` в `reset()` для **уже освобождённых** списков; guard на пустой `own_back()`; **батчинг** локов `SPARE_STATES`/`IDLE` в `list::recycle()` вместо поэлементного.
- **Ожидаемый эффект:** *оценка* — прямо адресует наш **`rst + cls = 17–19 ms`** (Раздел 6/7 прогресс-отчёта: «резерв в `HostList::reset`/`close`»). Реалистичная цель — снять несколько ms суммарно по 16 потокам `victory-list` и убрать аллокации `states`/`twins`/`deferred`.
- **Риски:** низкие, но **нельзя пропустить очистку у списка, который будет переиспользован** — условие «already-released» должно быть точным (у нас есть `HostList::epoch` / `buf_epoch` из Пакета AM, их semantics нужно сверить). Не трогает кэш шейдеров.
- **Флаг/откат:** `VICTORY_OPT_LIST_REUSE=0` + GUI.
- **Вердикт: ВОЛНА A.**

---

#### A6. `LARP_OPT_VIEW_MIRROR` — per-slot `null_kind`, теневые `strides`, lock-free `is_buffer`

- **Источник:** `larp-main/crates/larp-gpu/src/descriptor/host.rs:30-59` — 7 констант `NULL_KIND_{OTHER,CBV,BUF_SRV,BUF_UAV,DEFAULT_SRV,BUF_UAV_RAW,BUF_UAV_FLOAT}`, `null_kind_for(view)`, `null_kind_buf_uav(view)`; `:90` — **`null_kind: Box<[AtomicU8]>`** (per-slot, атомарный, без лока); `:111-112` — теневой upload-буфер `SLOT_STRIDES`/`SLOT_STRIDES_COUNT`. Флаг `perf_flags.rs:39-42`.
- **Куда к нам:** `crates/victory-gpu/src/descriptor/host.rs` — `null_for`, `HostHeap::note_buffer`, `strides`, `made`; `crates/victory-gpu/src/descriptor.rs`.
- **Механизм:** три независимых среза:
  1. **per-slot `null_kind`** (атомарный `AtomicU8`) → повторный `null_for` того же вида **не делает D3D12-вызов**;
  2. **теневые `strides`** → no-op WC GPU-memory flush не выполняется (запись в write-combined память дорогая, а повторная запись того же значения бессмысленна);
  3. **lock-free битсет `is_buffer`** в `HostHeap::note_buffer` поверх уже striped `HostHeap::made`.
- **Ожидаемый эффект:** *оценка* — бьёт по **`mk_lmiss = 71.1 ms`** и **`roots = 18.5 ms`**: убирает драйверные вызовы и WC-flush'ы на повторных слотах, снимает ещё один лок с горячего пути. Хорошо сочетается с нашим `kept_raw` / `raw_view_cached` (не конфликтует: это другой срез — null-вьюхи и strides, а не raw-дескрипторы).
- **Риски:** низкие. `null_kind` должен инвалидироваться при смене вида слота (в larp это атомарная запись на каждый `note`). Требует аккуратной стыковки с нашим `ListViews::made`/`buf_made` и `view_gen`. Не трогает `victory-shader` → кэш цел.
- **Флаг/откат:** `VICTORY_OPT_VIEW_MIRROR=0` + GUI.
- **Вердикт: ВОЛНА A.**

---

#### A7. `LARP_FAST_HEAP_TABLES` — ранний кэш `(list.id(), heaps)` в `heap_buffers` **и** `view_shifts`

- **Источник:** `larp-main/crates/larp-gpu/src/draw.rs:438-440` (комментарий: «Cached `(list_id, heaps, gpu)` for `heap_buffers` ([0]) and `view_shifts` ([1])»), `:3708-3721` (`fast_heap_tables()`, `view_shifts()` с ранней проверкой), вызовы `:3457, 3469`; флаг `perf_flags.rs:27-30`.
- **Куда к нам:** `crates/victory-gpu/src/draw.rs:3152` (`heap_buffers`) — у нас **есть** ранний выход по `self.host_strides_gpu != 0`, но **нет** пары `view_shifts` и **нет** кэша по ключу `(list.id(), heaps)`.
- **Механизм:** двухслотовый кэш `(list_id, heaps, gpu)` в `draw::State`: если список и набор хипов не изменились — ни `heap_buffers`, ни `view_shifts` не идут в глобальные структуры/локи вообще.
- **Ожидаемый эффект:** *оценка* — прямо адресует **`tbl_hit = 37.1 ms`** («повторный обход записей таблицы на списках с тысячами draw-вызовов»). На списках с ~9 500 вызовов это самый дешёвый способ срезать повторные проверки.
- **Риски:** очень низкие; ключ должен инвалидироваться при смене хипов/списка (у нас есть `epoch`/`buf_epoch` и `first_use`). Не трогает кэш шейдеров.
- **Флаг/откат:** `VICTORY_FAST_HEAP_TABLES=0` + GUI.
- **Вердикт: ВОЛНА A.**

---

#### A8. `LARP_OPT_SKIP_UNTOUCHED_LISTS` — не сабмитить пустые title-списки *(не описано в их env-доке)*

- **Источник:** `larp-main/crates/larp-gpu/src/host.rs:11126-11145`; флаг `perf_flags.rs:61-68` (**в `docs/environment-variables.md` отсутствует** — найдено только в коде).
- **Куда к нам:** `crates/victory-gpu/src/host.rs` (цикл сабмита), `crates/victory-gpu/src/list.rs` (`released()`, `is_title()`, `skippable_after_steps()`), `queue.rs`.
- **Механизм:** список, отданный без единой новой записи (title пересабмитил свой список без reset), **не исполняется**. Условия строго ограничены: `!pix::capturing() && !own && list.is_title() && !had_deferred && list.skippable_after_steps()` — **внутренние списки слоя (present, rt, capture, passrec) никогда не пропускаются**, т.к. они пишут прямо в host-list, минуя `deferred`. Список остаётся в `runs` для нормального reset аллокатора; `cardzones::discard(list)`.
- **Ожидаемый эффект:** *оценка* — меньше `ExecuteCommandLists`-записей и меньше работы аллокаторов/барьеров на пустых списках → прямой вклад в `victory-submit`. У нас 220–246 списков/кадр (`cardmeter`), часть из них заведомо пустые.
- **Риски:** средние-низкие. **Ключевой риск — пропустить список, который реально что-то делает.** Нужен точный аналог `skippable_after_steps()` с учётом наших `card_steps` / `defer_refresh` / `thin::replay`. Обязателен счётчик пропущенных (у larp `allocators::skipped_untouched()` под `diagnostics`).
- **Флаг/откат:** `VICTORY_OPT_SKIP_UNTOUCHED_LISTS=0` + GUI; по умолчанию стоит включить **после** A/B на живой машине.
- **Вердикт: ВОЛНА A (с обязательным A/B).**

---

#### A9. `LARP_OPT_COPY_BATCH` — единый `copy_send` вместо трёх раздельных

- **Источник:** `larp-main/crates/larp-gpu/src/host.rs:8081-8110+` (`small_and_heap_send`, `copy_send_refs`, `CopyRef`); флаг `perf_flags.rs:33-36`.
- **Куда к нам:** `crates/victory-gpu/src/host/send.rs`, `crates/victory-gpu/src/host.rs` (путь `copies`), `copystat.rs`, `land.rs`.
- **Механизм:** сливает **disjoint** `pieces_send` + `small_send` (не-readback) + `heapfeed` в **одну** сабмит-очередь `copy_send_refs`: **ноль per-copy COM-клонов**, батчевый retirement, сортировка/коалесинг смежных копий, а перекрывающиеся прогоны упорядочиваются на одном `ID3D12GraphicsCommandList7` через **`COPY_DEST` global enhanced barrier**. Readback-объекты сознательно остаются на графической очереди позади compute-полётов (:8077-8080).
- **Ожидаемый эффект:** *оценка* — прямо адресует **`copies = 11.6 ms`**. Меньше сабмитов, меньше COM-клонов, меньше барьеров.
- **Риски:** **средние** — это наш `CARD_COMPARE_BATCH` + Copy Engine `sync_bake` (`ahead::drain()`) + `split_send`/`SendPreludeBundle`. Нужно **сохранить наши инварианты**: placed-текстуры в `sync_bake` обязаны идти через 0.8-мс Copy Engine (иначе вернутся фризы `is_bake` 60–152 ms), а `VICTORY_UPLOAD_QUEUE>0` на Win10 без устранения WDDM-фризов запрещён. Коалесинг не должен сломать partial-mip guard (`copy.grown`).
- **Флаг/откат:** `VICTORY_OPT_COPY_BATCH=0` + GUI; включать только после проверки, что `sync_bake`/`ahead::drain` не затронуты.
- **Вердикт: ВОЛНА A → по риску ближе к B; брать после A1–A7, отдельным треком.**

---

#### A10. `LARP_AUDIO_LOCK` — `VirtualLock` страниц APU-хипа

- **Источник:** `larp-main/crates/larp-hle/src/modules/audio.rs:63-64` (`Block::locked`), `:175-195` (`lock_audio_pages(ptr, layout.size())`), `:234-246` (`audio_lock()`, `AUDIO_LOCKED: AtomicUsize`, **`AUDIO_LOCK_CAP = 1<<30`**).
- **Куда к нам:** `crates/victory-hle/src/modules/audio.rs` (у нас **0 хитов `VirtualLock` по всему репозиторию**).
- **Механизм:** страницы XMA-входа и кольцевых буферов APU-хипа удерживаются в working set процесса (до **1 GiB**), чтобы в длинной сессии, где большая часть committed-памяти вытеснена в pagefile, burst новых голосов не ждал подкачки страниц и не срывал дедлайн микшера. Освобождение при free блока (:195).
- **Ожидаемый эффект:** *замер larp* — фикс «audio stutter/crackle» (#515, #860) и «frame-82 audio lock fix» (#211). Для нас: убирает треск/заикание звука в длинных сессиях на 64 GB RAM при активном стриминге.
- **Риски:** очень низкие; жёсткий cap 1 GiB, opt-in. Не влияет на FPS напрямую, но убирает аудио-артефакты.
- **Флаг/откат:** `VICTORY_AUDIO_LOCK=1` (opt-in, как у larp) + GUI.
- **Вердикт: ВОЛНА A.**

---

#### A11. `LARP_STACKS_AT_KILL` + `LARP_TITLE_WATCHDOG=0` — диагностика зависаний без отладчика

- **Источник:** `larp-main/crates/larp-loader/src/crash.rs:385-401` (`writes_zero()` — `EXCEPTION_ACCESS_VIOLATION` + `ExceptionInformation[0]==1` + `[1]==0`, т.е. запись по адресу 0; `stacks_at_kill()` с одноразовым `DONE`); `larp-main/apps/larp/src/run.rs:961-988` (`LARP_TITLE_WATCHDOG=0`).
- **Куда к нам:** `crates/victory-loader/src/crash.rs` (добавить `writes_zero` + `stacks_at_kill` в существующие `filter()`:113 / `report()`:562), `crates/victory-loader/src/lib.rs` (`watchdog_quit_flag`), `apps/victory/src/run.rs`.
- **Уточнение (проверено):** **дамп стеков у нас уже есть целиком** — `crates/victory-loader/src/stacks.rs`: `dump_stacks_on_schedule()` (`VICTORY_STACKS=<сек>`), `dump_stacks()`, `other_threads()`, `frames_of()`, `start_of()`, `name_of()`. Новым является **только триггер** `writes_zero` + одноразовый `stacks_at_kill`, который зовёт наш существующий `dump_stacks()`, и `QuietTitleWatchdog`. Объём работ поэтому мал (~50 строк).
- **Механизм:** watchdog тайтла через 30 с после остановки frame-loop пишет в адрес 0 (`+0x23cf683`) и убивает процесс. При `LARP_STACKS_AT_KILL=1` **на первой такой записи печатаются стеки всех остальных потоков** — видно, в чём именно застрял frame-loop. `LARP_TITLE_WATCHDOG=0` говорит watchdog'у не завершать процесс (только build 1.0.2.1), чтобы длинный сталл не превращался в «краш».
- **Ожидаемый эффект:** *оценка* — **критично для нашей ситуации**: тесты идут на другой машине, без отладчика и без второй GPU. Это даёт имя залипшего места вместо голого `exit -2147483645`. Прямо помогает расследовать наши `asking`/`is_bake`/`max list` сталлы и 27-с ядерные дедлоки.
- **Риски:** нулевые для производительности (только diagnostics-путь). `TITLE_WATCHDOG=0` маскирует реальные зависания — использовать только при расследовании.
- **Флаг/откат:** `VICTORY_STACKS_AT_KILL=1`, `VICTORY_TITLE_WATCHDOG=0` + GUI (вкладка Diagnostics).
- **Вердикт: ВОЛНА A.**

---

#### A12. `LARP_WAIT_SPIN_US` — короткий спин перед блокирующим ожиданием

- **Источник:** `larp-main/crates/larp-hle/src/modules/waits.rs:1-70` — `MAX_WAIT_SPIN_US = 200`, `WAIT_POLL_INTERVAL = 1 µs`, `parse_wait_spin_us()` (clamp), `wait_spin_us()` (фиксируется при инициализации модуля, до резолва импортов тайтла), предупреждение при запросе >200.
- **Куда к нам:** `crates/victory-hle/src/modules/kernel.rs` / наш аналог waits (`WaitForSingleObject`/`Ex`-обёртки).
- **Механизм:** все **не-alertable** single-object wait'ы тайтла с ненулевым таймаутом кратко поллятся (`spin_loop`, шаг 1 µs) перед блокировкой. Alertable wait'ы спин обходят. Без RVA-фильтра по вызывающему.
- **Ожидаемый эффект:** *оценка* — снижает латентность пробуждения на коротких ожиданиях (релевантно для `victory-submit` и `asking`). **Но:** док larp прямо предупреждает «see the FAQ before enabling», а более длинный спин «can steal time from workers» — на 8C/16T 7800X3D это реальный риск.
- **Риски:** средние (CPU-бюджет). Строго opt-in, OFF по умолчанию, cap 200 µs.
- **Флаг/откат:** `VICTORY_WAIT_SPIN_US=<0..200>` + GUI-слайдер.
- **Вердикт: ВОЛНА A по объёму работ, но включать только после A/B на 7800X3D.**

---

#### A13. `LARP_AGILITY=0` — bisect-переключатель runtime'а D3D12

- **Источник:** `larp-main/apps/larp/src/agility.rs:22-52` — `choose()`: `LARP_AGILITY=0|off|system` → runtime Windows; нет `D3D12\D3D12Core.dll` рядом → runtime Windows; **DLL другой версии → запросить именно её версию** (запрос 620 у файла 1.618/1.614 заставляет Windows отказаться от Direct3D 12 altogether, `0x887E0003`).
- **Куда к нам:** `apps/victory/src/agility.rs:20-23` (`STAGED_DEFAULT=620`) — у нас **есть** автоопределение версии, но **нет явного выключателя**.
- **Механизм / зачем:** позволяет отделить `device removed`, связанный с Agility-runtime, от не связанного с ним. При `=0` buffer views делаются by-element (у системного runtime нет `ID3D12Device15`).
- **Ожидаемый эффект:** *оценка* — диагностическая ценность: у нас были чёрные экраны и `device removed` на входе в мир; это дешёвый способ бисекции без пересборки.
- **Риски:** нулевые (opt-in). **Важно:** при `=0` наш SM 6.6 на Win10 перестаёт работать — это ожидаемо и должно логироваться.
- **Флаг/откат:** `VICTORY_AGILITY=0` + GUI (Diagnostics).
- **Вердикт: ВОЛНА A (тривиально).**

---

### ВОЛНА B — средний риск / средний-высокий ROI (opt-in или отдельные фичи)

---

#### B1. **Трёхуровневый ключ шейдерного кэша** — *главный структурный enabler всего аудита*

- **Источник:**
  - `larp-main/crates/larp-shader/src/lib.rs:40-136`: `SCOPED_*` (8 подсистем), **`sources()`** (27 core-файлов), **`scoped_sources()`**, **`aux_sources()`** (5 файлов: `buffer_tests.rs`, `host.rs`, `rect.rs`, `validator.rs`, `ir/tests.rs`), **`SWITCHES`** (ровно 4: `LARP_LOOP_REPORT`, `LARP_MESH_EDGE_FLAGS`, `LARP_SHADER_LOOP_LIMIT`, `LARP_SHADER_OPT`).
  - `larp-main/crates/larp-gpu/src/shader_cache.rs:44-124`: `build()` хэширует **только** `sources()` + сам `shader_cache.rs` + `host_float_bits()` + `SWITCHES`; per-program ключ — `emit::rules_for(container)` (:124, :449).
  - `larp-main/crates/larp-shader/src/emit/by_hash.rs:506` — `pub fn rules_for(container: &[u8]) -> [u8; 32]`.
  - **Тест-доказательство:** `shader_cache.rs:472-540` `scoped_rules_invalidation_preserves_unaffected_cache_entries` — «Independent change in each scoped bucket invalidates only that 1 entry; 3 remain warm», «Aux-only edit leaves both `build_digest` and `rules` unchanged: **0 misses**».
- **Куда к нам:** `crates/victory-shader/src/lib.rs` (сейчас **40 строк, реестра нет вообще**), `crates/victory-gpu/build.rs:29-63`, `crates/victory-gpu/lockfile.rs`, `crates/victory-gpu/src/shader_cache.rs:147-216` (`build()`), `:74` (`KEYED: [&str; 54]`).
- **Механизм / чем отличается от нашего:**
  Наш `build.rs:33-49` **обходит весь каталог `crates/victory-shader/src` и хэширует каждый файл** (имя + длина + байты). Следствие: **правка любого файла, включая тесты, инвалидирует все 25 789 шейдеров**. Это и есть наш «строгий правило по кэшу» из прогресс-отчёта.
  larp делит источники на три класса: **core** (глобальный ключ), **scoped** (ключ per-program, только для шейдеров, которые реально используют подсистему), **aux** (не хэшируются вовсе). Плюс per-hash таблицы правил (`emit/by_hash/*.rs`, `emit/sites/table.rs`) тоже keyed per-program.
- **Ожидаемый эффект:** *оценка, но стратегически решающий* — превращает большинство наших будущих правок транслятора из **Cache: FULL** в **Cache: PARTIAL/NONE**. Это **снимает главный блокер Волны C** и позволяет брать шейдерные фиксы без одноразового холодного прогрева 25 789 шейдеров на 4080 Super.
- **Риски:** **средние, требует дисциплины.** Любой новый модуль вне `by_hash/*.rs` и `sites/table.rs` **обязан** быть зарегистрирован в `sources()` (правило `larp-main/AGENTS.md` §1), иначе stale-трансляции будут молча переиспользованы. Нужен наш аналог теста `scoped_rules_invalidation_preserves_unaffected_cache_entries` + теста «все файлы покрыты одним из трёх классов». Сам перенос реестра **меняет `build()` → одноразовая инвалидация текущего кэша** (штамп `t-a42ba4728dacddc4` сменится). Это цена, которую стоит заплатить **один раз**, чтобы дальше не платить.
- **Флаг/откат:** не нужен флаг, нужен **новый штамп кэша** + сохранить старую папку (`victory caches --delete` уже есть). GUI: показать штамп и класс инвалидации.
- **Вердикт: ВОЛНА B, но делать ПЕРВОЙ среди всех шейдерных работ — до Волны C.**

---

#### B2. `LARP_KEEP_DRAWN_PIPELINES` / `drawn-pipelines.txt` — hot-PSO residency без 64 GB RAM

- **Источник:** `larp-main/crates/larp-gpu/src/pipeline/make.rs:425-480` — `parse_keep_drawn_pipelines`, `keep_drawn_pipelines_enabled` (с проверкой `preload_asked`, чтобы `LARP_PRELOAD=0 ` с пробелом читался как обычный запуск), `drawn_commit_headroom_low`, `refresh_drawn_commit_guard`, **`DRAWN_LOW_COMMIT_HEADROOM_BYTES` = 4 GiB**, `DRAWN_COMMIT_LOW`/`DRAWN_COMMIT_WARNED`, `drawn_before(key)`; `pipeline/created.rs` (`drawn()`, запись каждые 20 с и при выходе).
- **Куда к нам:** `crates/victory-gpu/src/pipeline/known.rs`, `pipeline/library.rs`, `pipeline/make.rs`, `apps/victory/src/warm.rs`.
- **Механизм:** записываются **только те графические пайплайны, которые реально запрашивали draw'ы** в прошлых запусках (`drawn-pipelines.txt`), и со второго старта именно этот горячий subset держится резидентным в RAM. Нулевая конкуренция за локи на горячем пути. Retention **автоматически приостанавливается**, если Windows commit headroom < 4 GiB; отключается при `LARP_PRELOAD=1`.
- **Ожидаемый эффект:** *замер larp* — «eliminating first-use driving hitches on 16–32 GB PCs without needing 64 GB RAM» (v1.1.11). Для нас: убирает хитчи первого использования PSO при езде по городу — это наш `pipe = 9.5 ms` и спайки при входе в мир.
- **Применимость к нашему ригу:** у нас **64 GB RAM** и 16 GB VRAM → 4 GiB commit-guard делает фичу безопасной; VRAM она не ест (это **системная** RAM). Наш `VICTORY_DROP_DXIL=1` (−585 MB RAM) и `VICTORY_LIBRARY_REBUILD` с ней совместимы.
- **Риски:** низкие-средние. Нужен точный учёт commit headroom (у нас уже есть `available_commit`/`commit_left`/`commit_growth` в `residency.rs:25-50` — переиспользовать). Не трогает `victory-shader`.
- **Флаг/откат:** `VICTORY_KEEP_DRAWN_PIPELINES=0` + GUI.
- **Вердикт: ВОЛНА B (высокий ROI).**

---

#### B3. `LARP_WARM_MANIFEST` — пропуск трансляции, если blob уже на диске

- **Источник:** `larp-main/crates/larp-gpu/src/pipeline/manifest.rs:18-66` — файл **`warm-manifest-v1.bin`** рядом с blobs; `MAGIC = b"VICMAN01"`, `IDENTITY = 32` байта, `RECORD = 32` байта (key + имя blob'а, по 16 байт = 32 hex-цифры); torn-последняя-запись игнорируется, при дубле key побеждает более поздняя; пишется целиком через temp+rename тем, кто сохраняет `save_created`; **`RUNTIME_ONLY: [&str; 15]`** — список переменных, которые **не** влияют на имя blob'а (`LARP_PRELOAD`, `LARP_KEEP_*`, `LARP_QUAD_*`, `LARP_PIPELINE_WAIT_MS`, `LARP_PIPELINE_HOLD_PRIORITY`, `LARP_PIPELINE_BLOBS_MEMORY_MB`, `LARP_WORKER_STACK_MB`, `LARP_LOG`, …). Режим `verify` — транслировать всё равно и предупреждать о расхождении имён.
- **Куда к нам:** `crates/victory-gpu/src/pipeline/library.rs`, `pipeline/known.rs`, новый `pipeline/manifest.rs`; `apps/victory/src/warm.rs`, `caches.rs`.
- **Механизм:** на старте для каждого пайплайна, собранного в прошлом запуске **той же сборки**, манифест говорит имя его blob-файла → **шейдеры не транслируются вообще**, если файл уже на диске. Identity включает сборку, драйвер, D3D12-runtime, replacement-шейдеры, настройки трансляции и все `LARP_`/`VKD3D_` переменные **кроме** runtime-only.
- **Ожидаемый эффект:** *оценка* — резко сокращает тёплый старт (у нас прогрев 25 789 шейдеров — самая дорогая операция при переезде на другую машину). Особенно ценно в связке с B1: после scoped-ключей манифест переиспользует нетронутые трансляции.
- **Риски:** средние. **Identity обязан включать всё, что меняет DXIL-байты**, иначе получим stale-кэш. Наш `lockfile.rs` (хэш `Cargo.lock` только по зависимостям `victory-shader`) — правильная основа; нужно добавить наш аналог `RUNTIME_ONLY`, чтобы наши многочисленные `VICTORY_*` runtime-флаги **не** сбрасывали манифест.
- **Флаг/откат:** `VICTORY_WARM_MANIFEST=0|verify` + GUI.
- **Вердикт: ВОЛНА B.**

---

#### B4. `LARP_PIPELINE_WAIT_MS` + урок о cold-run drop'ах

- **Источник:** `larp-main/crates/larp-gpu/src/pipeline/make.rs:733-750` (`parse_wait_budget`, `pipeline_wait_budget`), и **важнейший комментарий :752-765**: два холодных запуска **дропнули первые кадры работы**, которую тайтл создаёт один раз и несёт из кадра в кадр (пряди волос, кэши неба и света) — и картинка оставалась неправильной **минутами** после того, как все пайплайны были собраны; тёплый запуск той же сборки не дропнул почти ничего. Отсюда разделение `wait` / `wait_lasting` и `feed_watchdog_at`.
- **Куда к нам:** `crates/victory-gpu/src/pipeline/make.rs`, `pipeline/host.rs`, `draw.rs` (путь ожидания PSO).
- **Механизм:** opt-in per-frame бюджет ожидания (ms) для **не-lasting** графических пайплайнов; для lasting — ждать сколько нужно, ничего не дропать.
- **Ожидаемый эффект:** *оценка* — убирает shader-compilation хитчи при езде, **не ломая** волосы/небо/свет. Для нас это прямая защита от регрессий вида «исчезающие волосы» / «чёрные маски», которые мы уже ловили.
- **Риски:** средние. **Главный риск — дропнуть lasting-пайплайн.** Переносить вместе с классификацией lasting/non-lasting, а не только бюджет.
- **Флаг/откат:** `VICTORY_PIPELINE_WAIT_MS=<ms>` (OFF по умолчанию) + GUI.
- **Вердикт: ВОЛНА B.**

---

#### B5. `LARP_QUAD_VARIANT_WAIT=0` / `LARP_QUAD_PREWARM`

- **Источник:** `larp-main/crates/larp-gpu/src/pipeline/make.rs:725-731`; описание в `docs/environment-variables.md:121, 130`.
- **Куда к нам:** `crates/victory-gpu/src/pipeline/make.rs`, `pipeline/samplers.rs`, `draw.rs` (quad sample mask variant).
- **Механизм:** по умолчанию draw **не ждёт** создания своего quad-mask-варианта (dithered fade-in), а рисуется базовым пайплайном, пока workers не сделают вариант (несколько кадров при первом появлении). Альтернатива — ожидание на потоке тайтла **0.3–1.8 с на каждый**. `LARP_QUAD_PREWARM=1` дополнительно прогревает варианты всех пайплайнов, которые могут их взять (opt-in, потому что «guessing variants caused real creations on warm starts», #109). Прогретые варианты держатся резидентно, но **приостанавливаются ниже 4 GiB commit headroom**.
- **Ожидаемый эффект:** *замер larp* — устраняет 0.3–1.8-с фризы на первом fade-in draw. Для нас: убирает редкие, но очень заметные статтеры.
- **Риски:** низкие для `QUAD_VARIANT_WAIT=0` (визуально fade-in несколько кадров рисуется «whole» — это осознанный компромисс, нужно проверить на нашей сцене); средние для `QUAD_PREWARM` (лишние создания PSO + RAM).
- **Флаг/откат:** `VICTORY_QUAD_VARIANT_WAIT=1` / `VICTORY_QUAD_PREWARM=1` + GUI.
- **Вердикт: ВОЛНА B.**

---

#### B6. RAM-aware число pipeline-workers + приоритет menu-hold

- **Источник:** `larp-main/crates/larp-gpu/src/pipeline/make.rs:1935-1980` — `worker_count()`, `default_workers_for(logical, ram_gib)`, `hold_workers_for(...)`, `total_ram_gib()`; `LARP_PIPELINE_HOLD_PRIORITY` (`below`/`normal`).
  **Замеры larp (приведены в комментарии :1930-1940):** 344 s при 8 in-flight (каждый в 1.24× дольше), 710 s при 24 (в 2.06× дольше) → эффективная параллельность **6.5 vs 11.7** компиляций; offline 32 потока собрали **83 579** пайплайнов за **253 s**.
  RAM-капы: 4 worker'а до 16 GB, 6 до 24, 12 до 32, 16 до 64, 24 выше; каждый worker ≈ **0.5 GB**.
- **Куда к нам:** `apps/victory/src/warm.rs` (у нас лимит `<= 8` **процессов** ради AMD), `crates/victory-gpu/src/pipeline/make.rs`, `cores.rs`.
- **Механизм:** дефолт = 75% логических процессоров (2..24), **и 1 на логический процессор пока игра держится в меню** для первой компиляции; оба капаются объёмом RAM. Именованные режимы `low/medium/high/max`. Приоритет workers в menu-hold — `below normal` (вариант `normal` даёт ~3% в одном замеренном паре прогонов, но конкурирует со всей системой).
- **Ожидаемый эффект:** *оценка на базе их замеров* — наш 7800X3D (16 LP) + 64 GB → 12 workers дефолт / 16 в menu-hold; наш 9950X (32 LP) + 64 GB → 16/24. Это **быстрее холодного прогрева**, чем наш текущий лимит 8 процессов, и при этом RAM-безопасно. Важно: наш лимит 8 был введён ради **AMD-драйвера**, а не ради RAM — на NVIDIA его можно поднять.
- **Риски:** низкие-средние. Поднять параллелизм на NVIDIA, **сохранив `<= 8` для AMD** (`old_amd()`/`is_amd()` гейт). Следить за commit headroom (каждый worker 0.5 GB).
- **Флаг/откат:** `VICTORY_PRELOAD_THREADS=low|medium|high|max|<n>` + `VICTORY_PIPELINE_HOLD_PRIORITY` + GUI.
- **Вердикт: ВОЛНА B.**

---

#### B7. `LARP_DESCRIPTOR_STRIPES=1|2` — шардирование per-slot локов + бенчмарк

- **Источник:** `larp-main/crates/larp-gpu/src/descriptor/host/stripes.rs:1-81` (весь файл) — `Stripes{bits, hash}`, `new(count, mode)`: cap = 6/10/14 бит для mode 0/1/2, `bits = count.min(1<<cap).next_power_of_two().trailing_zeros().clamp(6, cap)`; `at(index)`: при hash — `(index.wrapping_mul(0x9e37_79b1) >> (32-bits))`, иначе `index & 63`. **Mapping фиксируется на всю жизнь хипа** — каждый reader/writer/eviction-check/try-lock обязан выбрать тот же stripe (:5-7). Тесты: границы 64..=16384, разброс регулярных stride'й (>200 уникальных из 256 при mode 2), mode 0/3/255 сохраняют исходный mapping.
  **Бенчмарк:** `larp-main/tools/descriptor_locks.rs:1-120` — standalone, `rustc --edition 2024 -O`, **без GPU и без файлов игры**; `T=8` потоков, `N=65536` операций, `S=1<<20` слотов, 5 паттернов (sequential / random / colliding strides / shared slots / mixed), 14 раундов (2 warmup отбрасываются), `pitch = 64/size_of::<Mutex<()>>()` (cache-line padding), CSV `elapsed_ms` + `contended` (failed try-lock).
- **Куда к нам:** `crates/victory-gpu/src/descriptor/host.rs` (`self.kept[index]` per-slot `Mutex`, `replace_kept_ref`, eviction/try-lock пути); новый `crates/victory-gpu/src/descriptor/host/stripes.rs`; `tools/descriptor_locks.rs` (у нас папки `tools/` нет).
- **Механизм:** вместо 64 локов по младшим битам слота — **хэш слота** в 1024 (mode 1, 64 KiB на хип) или 16384 (mode 2, 1 MiB на хип) cache-line-разнесённых локов, масштабируемых с размером хипа. Доступ к **одному и тому же** слоту по-прежнему сериализуется; снимается конкуренция **разных** слотов, попавших в один лок.
- **Ожидаемый эффект:** *оценка* — прямо адресует **`mk_lhit = 34.8 ms`** («каждый слот-хит всё ещё берёт per-slot `Mutex`») и часть **`roots = 18.5 ms`**. На 16 потоках `victory-list` с 65 536-слотовым `ListViews` коллизии 64 локов почти гарантированы. Бенчмарк позволит **измерить CPU-выигрыш без игры и без GPU** — это ровно то, что нам нужно при недоступной тестовой машине.
- **Риски:** низкие-средние. **Критично:** все пути (включая eviction и try-lock) должны использовать один mapping; иначе — гонки. mode 0 сохраняет текущее поведение → безопасный откат. RAM: +1 MiB на большой хип (при 16 GB VRAM и 64 GB RAM несущественно).
- **Флаг/откат:** `VICTORY_DESCRIPTOR_STRIPES=0|1|2` (дефолт 0, как у larp; требует рестарта) + GUI.
- **Вердикт: ВОЛНА B (высокий ROI, низкая стоимость проверки).**

---

#### B8. `LARP_KEPT_MIPS_MB` + `LARP_TEXTURE_DETAIL` — прямое давление на 16 GB VRAM

- **Источник:** `larp-main/crates/larp-gpu/src/mips.rs:1690-1720` + `kept_limit(target, cap)`: при отсутствии override — **`(target/24).clamp(128 MiB, 512 MiB)`**; `kept_cap()` / `parse_kept_cap()` (`mb.min(1<<20) << 20`); эвикшен `drop_oldest(frame)` пока `free < asked`, где `asked = used + reserve − target`.
  `LARP_TEXTURE_DETAIL`: `larp-main/crates/larp-game/src/settings.rs:432-441` — «each level down takes about **three quarters** off the nearest textures' memory on the card», применяется **на всех дистанциях**, `When::Now` (живой переключатель).
- **Куда к нам:** `crates/victory-gpu/src/texture.rs`, `texback.rs`, `resource.rs` (`want_level`, `let_go_idle`), `crates/victory-gpu/src/pool.rs`; GUI-лаунчер.
- **Механизм:** (1) потолок кэша неиспользуемых mip-уровней, привязанный к **бюджету карты**, а не фиксированный; (2) принудительное огрубление streamed-текстур на 1–2 уровня **везде**, а не только вдали — аварийный клапан для карты, чья память заполняется.
- **Ожидаемый эффект:** *оценка* — на 4080 Super 16 GB это самый прямой рычаг против `E_OUTOFMEMORY`/чёрных текстур и против priority-thrashing. −¾ памяти ближайших текстур на каждый уровень — очень существенно. Наш `VICTORY_SMALL_WHEN_FULL=1` (256 KiB mip-tail) — аварийный, а это **проактивный**.
- **Риски:** **визуальные** (текстуры грубее). `TEXTURE_DETAIL` — строго opt-in, по умолчанию `full`. `KEPT_MIPS_MB` — безопаснее (кэш неиспользуемых mip'ов, может перечитывать текстуры при возврате в зону).
- **Флаг/откат:** `VICTORY_KEPT_MIPS_MB=<n>` (дефолт `target/24` clamp 128–512) + `VICTORY_TEXTURE_DETAIL=0|1|2` + GUI-слайдер с предупреждением о картинке.
- **Вердикт: ВОЛНА B.**

---

#### B9. `LARP_MEMORY_ORPHANS` — освобождение host-копий, которые держит только адресная таблица

- **Источник:** `larp-main/crates/larp-gpu/src/memory.rs:140-180` — `ORPHANS[2]`, `orphaned(holders, used, now) = holders == 1 && used + IDLE_FRAMES <= now` (**8 кадров**), `orphans_let_go()` (`LARP_MEMORY_ORPHANS=1`, OFF), `struct LetGo(Vec<Arc<Shadow>>)` с `Drop` → `crate::host::retire(shadow)` (объявлен **до** guard'а таблицы, чтобы лок отпускался раньше).
- **Куда к нам:** `crates/victory-gpu/src/memory.rs`, `shadow.rs`, `resource.rs` (`forget_resource`, `let_go_idle`).
- **Механизм:** host-копия, на которую ссылается **только** адресная таблица memory-reading шейдеров (`Arc::strong_count == 1`) и которую никто не называл 8 кадров, освобождается; её страницы обнуляются как при любом возврате номера → шейдер, который всё же дотянется, отметит fault и получит актуальную копию.
- **Ожидаемый эффект:** *оценка* — экономия host-RAM в длинных сессиях (у larp это #468, «experimental»). complement к нашему амортизированному `forget_resource` (1/256).
- **Риски:** **визуальные, не проверено в игре** — сам larp пишет: «A shader that reaches such a copy's pages after it is let go reads zeros for a frame … which no run in the world has been checked for yet». Строго opt-in.
- **Флаг/откат:** `VICTORY_MEMORY_ORPHANS=1` (OFF) + GUI; лог `memory:` раз в минуту с числом освобождённых.
- **Вердикт: ВОЛНА B (opt-in, эксперимент).**

---

#### B10. `LARP_GUARD_HOT` — «горячие» блоки отдыхают без guard'а *(ДУБЛЬ: у нас уже есть)*

> **⚠️ Корректировка по итогам проверки:** **`VICTORY_GUARD_HOT` у нас уже реализован** — `crates/victory-gpu/src/watch.rs:2889` (`hot_rest`), `:3098` (лог «blocks found hot / rests longer for it»), `:4168-4182` («renderer port #6, `VICTORY_GUARD_HOT=<ms>`; unset or 0: …», гейт через `crate::ab::pick`). Пункт оставлен только как справка: **переносить нечего**, возможен лишь A/B-подбор значения на Win10.

- **Источник:** `larp-main/crates/larp-gpu/src/watch.rs:555-595` — `Guards::guarded_at: BTreeMap<usize, Instant>`, `Guards::hot: BTreeMap<usize, Instant>`, `hot()`: дефолт **20 ms под Wine, 0 (OFF) на Windows**; clamp `ms.min(10_000)`.
  **Замер larp (RTX 5070 Ti, Proton):** кадров >70 ms **331 → 286** при 20 ms; 50 ms срезали столько же, но **стоили 1.4 fps**.
- **Куда к нам:** `crates/victory-gpu/src/watch.rs` (`GUARDS`, `wait_open_done`, `stream_written`).
- **Механизм:** write-fault, открывший блок вскоре после его guarding'а, делает блок «горячим»: он отдыхает N ms **без guard'а**, а каждый guarding диапазона, содержащего его, репортит его как written → копия забирает его при каждом refresh. **Ни одна запись не теряется**, но нет ни fault'а, ни смены защиты.
- **Ожидаемый эффект:** *оценка для Win10* — потенциально бьёт по **`asking = 20.3–22.3 ms`** (наши `Kern ask ms` — это именно `VirtualProtect`/VAD-блокировки). **Но:** larp включает это только под Wine, где fault = сигнал, а смена защиты ждёт один лок Wine на всё адресное пространство. На Windows цена другая, и **наш Win10-тюнинг `4 / 64 MiB / 8` уже оптимизирован под `MmAddressCreationLock`/VAD**. Их замер на Proton **нельзя переносить на Win10 напрямую**.
- **Риски:** **средние-высокие для нашего инварианта.** Обязательно A/B на Win10 с замером `Kern ask ms`; не менять `MAX_VIEW_BUCKETS`/`SPREAD_CHUNK`/`UNDER_THREADS`.
- **Флаг/откат:** `VICTORY_GUARD_HOT=<ms>` (OFF на Windows, как у larp) + GUI.
- **Вердикт: ВОЛНА B (opt-in, только после замера).**

---

#### B11. `LARP_FG_PACE_MADE` — пейсинг Frame Generation от момента готовности кадра GPU

- **Источник:** `larp-main/crates/larp-gpu/src/dlssfg.rs:2369-2392` — `pace_from_made()` (ON unless `0`), `clamp_step(step)` = `step.clamp(4 ms, 160 ms)`, **`anchor_wait_cap(interval, each)`** = `interval/(each+1)` минус `margin = min(1 ms, slot/4)`; комментарий: «Capping the shift … keeps `Kept` strictly ahead of the next title present at 2x, 3x, and 4x».
- **Куда к нам:** `crates/victory-gpu/src/streamline.rs`, `streamline/plan.rs`, `streamline/fg_rect.rs`, `streamline/gate.rs`.
- **Механизм:** шаги между показанными кадрами отсчитываются **от момента, когда GPU сделал первый сгенерированный кадр**, а не от present'а тайтла. Раньше сгенерированный кадр доходил до экрана на GPU-время генерации позже, а собственный кадр тайтла держал свой слот → **интервалы чередовались короткими и длинными (judder при чётном множителе)**. Плюс clamp измеренного шага 4–160 ms и cap сдвига anchor'а, чтобы `Kept` не обогнал следующий present тайтла.
- **Ожидаемый эффект:** *оценка* — **прямо релевантно нашему DLSS 3 FG 2x на 4080 Super**: убирает равномерный judder при 2×, делает frame pacing ровным. Это «бесплатный» прирост воспринимаемой плавности без прироста FPS.
- **Риски:** низкие-средние; нужен корректный fence-wait бюджет (у larp capped). Взаимодействует с нашим `VICTORY_FRAMEGEN_SNAPSHOT`, `FRAMEGEN_RESERVE_MB`, `gate.rs` (`VICTORY_FRAMEGEN_MIN_FPS`).
- **Флаг/откат:** `VICTORY_FG_PACE_MADE=0` для отката (дефолт ON, как у larp) + GUI.
- **Вердикт: ВОЛНА B (высокий ROI для нашего основного рига).**

---

#### B12. Политика `LARP_NVIDIA_SHADOW_REPLACE` — обход `ptxas` OOM на Blackwell

- **Источник:** `larp-main/crates/larp-gpu/src/shader_replace.rs:930-975` — `enum NvidiaShadowPolicy{UseO3, UseOd, SkipByOverride, SkipMissingOd}`, `nvidia_shadow_policy(hash, stage, env_override, driver_version, is_blackwell, has_od)`.
  Правило: только `stage=="compute" && hash=="191ecaed66eea3b1"` (`CS_ShadowRenderTiledCascades`); **Blackwell && driver `61600..62100` → `-Od` sidecar** (или `SkipMissingOd`, если папки `nvidia-od/` нет); **Ada/Ampere/Turing → `-O3`** (#1201, чтобы не регрессировали блочные тени). Override: `1|o3|on`, `od`, `0|off|skip`.
- **Куда к нам:** `crates/victory-gpu/src/pipeline/journal.rs` (наш crash-blacklist), `shader_cache.rs`, `crates/victory-shader/src/emit/by_hash.rs` (наш per-hash аналог).
- **Механизм / почему важно для нас:** наш прогресс-отчёт фиксирует драйверы **581.80 и 617.42** на 5090. `617.42` попадает в диапазон `616.00..620.99` → **известная утечка `ptxas` 40–139 GB** (#249/#452). larp решает это **не отключением шейдера**, а выбором `-Od`-варианта именно для этого шейдера на этом драйвере.
- **Ожидаемый эффект:** *замер larp* — устраняет `ptxas` OOM-лик на Blackwell 616.x–620.x. Для нас: снимает один из кандидатов на причину нестабильности 5090 (хотя наш основной инцидент — оплавленный 12V-2x6, т.е. аппаратный).
- **Риски:** средние. Требует либо механизма replacement-шейдеров (см. C7), либо **нашего per-hash правила с двумя вариантами оптимизации**. `-Od` на Ada **нельзя** (блочные тени). Не трогает общий ключ транслятора, если сделать per-hash → **Cache: PARTIAL**, а не FULL.
- **Флаг/откат:** `VICTORY_NVIDIA_SHADOW_REPLACE=auto|o3|od|0` + GUI; автодетект `is_blackwell` + версия драйвера.
- **Вердикт: ВОЛНА B (но зависит от C7 / B1).**

---

#### B13. `larp-tracy` + `tools/frame-report` + `tools/measure` — профилирование и A/B-доказательства

- **Источник:**
  - `larp-main/crates/larp-tracy/src/lib.rs:1-45` — feature `tracy`; клиент слушает `127.0.0.1:8086` (`TRACY_PORT`), **ничего не собирает, пока profiler не подключился**; без feature **все макросы компилируются в ничто** (аргументы type-checked, но не вычисляются). API: `zone!`, **`zone_fine!`** (для путей, исполняемых тысячи раз за кадр — только при `LARP_TRACY_FINE=1`), `location!`/`Zone::at`/`Zone::named`, `frame_mark`/`frame_mark_named!`, `plot!`, `message!`, **`CardRow`** (зоны по часам GPU, строка на очередь), `thread_name`/`title_thread_name`. Пример использования: `host.rs:8085` `let _zone = larp_tracy::zone!("small_and_heap_send");`.
  - `larp-main/tools/frame-report/frame_report.py` (7 KB) + `README.md` + `test_frame_report.py` (9 KB): оконное сравнение логов, CSV по presentation-summary timestamp'ам, JSON с **FPS из frame-weighted ms**, **медианой оконных P95** и максимальным интервалом; прямо предупреждает «A full-run P95 cannot be reconstructed from window percentiles»; опциональные GPU-колонки при `LARP_CARD_TIMES=1`; **VRAM / shared GPU memory use + budgets + peak %** из card-memory summary.
  - `larp-main/tools/measure/analyze.py` (34.5 KB) + `ANALYZE.md` + `report.schema.json` + `tests/` (43 KB): читает `<tag>.summary.json` + PresentMon CSV (**v2 `TimeInMs`/`CPUStartTimeInMs`, v1 `TimeInSeconds`, старые**) + лог; вердикты **pass(0) / fail(1) / inconclusive(2)**; **редактирует** usernames/пути/hostname/e-mail/IP; хэши identitiy только локально, в отчёт идут SHA-256.
- **Куда к нам:** новый `crates/victory-tracy/`, новый каталог `tools/`; интеграция с нашими `crates/victory-gpu/src/timeline/` (report/record/hooks), `cardmeter.rs`, `popwatch.rs`, `host/rtstamps.rs`, `host/stamps.rs`.
- **Механизм / ценность для нас:** у нас есть собственный GPU-профайлер по аппаратным таймстемпам (`cardmeter`, `rtstamps`) и саб-профайлеры `VICTORY_THIN`/`mk[...]`, но **нет CPU-трейсинга с нулевой стоимостью в выключенном состоянии** и **нет стандартизованного A/B-отчёта**. Tracy закрывает первое (и `CardRow` даёт GPU-зоны по очередям — то, что наш `cardmeter` делает ad-hoc). `frame-report` + `measure` закрывают второе: **воспроизводимые, редактируемые доказательства «до/после»** — именно то, чего требует наш процесс портирования при недоступной тестовой машине.
- **Ожидаемый эффект:** *оценка* — не FPS, а **скорость и достоверность итераций**: возможность атрибутировать `max list = 35 ms` и `ind = 158–178 ms` по конкретным вызовам, и сравнивать прогоны статистически корректно (frame-weighted FPS, медиана оконных P95, а не наивный полный P95).
- **Риски:** нулевые в release без feature. `zone_fine!` на горячих путях включать только при подключённом profiler'е и `LARP_TRACY_FINE=1`. Python-инструменты требуют Python 3.9+/3.10+ (стандартная библиотека, без зависимостей).
- **Флаг/откат:** feature `tracy` + `VICTORY_TRACY_FINE=1`; отдельный профиль сборки `tracy` (у larp `[profile.tracy] inherits = "release"`, `Cargo.toml:81-85`) — у нас уже есть `target-diag`, добавить `target-tracy`.
- **Вердикт: ВОЛНА B (инфраструктура, делать рано — она ускоряет все остальные треки).**

---

#### B14. NVIDIA Aftermath (`aftermath.rs`)

- **Источник:** `larp-main/crates/larp-gpu/src/aftermath.rs` (17.6 KB). У нас **0 хитов `aftermath`/`Aftermath`** по всему дереву.
- **Куда к нам:** новый `crates/victory-gpu/src/aftermath.rs`; стыковка с `host.rs` (device removal), `tdr.rs`, `faultbook.rs`, `book.rs`.
- **Механизм:** GPU crash dumps NVIDIA Aftermath — дают **имя шейдера и место внутри него** при device removed/TDR, чего DRED не даёт (DRED даёт breadcrumbs + page fault address).
- **Ожидаемый эффект:** *оценка* — дополняет наш уже богатый `VICTORY_D3D12_DRED` (`light`/`faults`). Критично для расследования `nvlddmkm` ID 14 / `0x116` / `device removed` на входе в мир, которые мы фиксировали.
- **Риски:** низкие; требует `NSight Aftermath SDK` DLL (распространяемый, но **не коммитить бинарники** — правило `larp-main/AGENTS.md` §1 и наше правило деплоя). Opt-in.
- **Флаг/откат:** `VICTORY_AFTERMATH=1` + GUI (Diagnostics).
- **Вердикт: ВОЛНА B.**

---

#### B15. DirectStorage: воспроизводимый submit-бенчмарк *(staging-override — ДУБЛЬ)*

> **⚠️ Корректировка по итогам проверки:** **`VICTORY_DSTORAGE_STAGING_MB` у нас уже есть** — `crates/victory-hle/src/modules/dstorage.rs:358-368` (`set_staging_buffer_size`, floor 256 MiB headroom), плюс наш собственный `VICTORY_DSTORAGE_STAGING_NEXT` (`:373-381`). Переносить staging-override **не нужно**. Новым является **только бенчмарк**.

- **Источник:** `larp-main/crates/larp-hle/src/modules/dstorage/submit_bench.rs` + **`larp-main/docs/dstorage-submit-benchmark.md`** (29 строк, прочитан целиком). Для справки их staging: `dstorage.rs:233-250` — `staging_override()` (clamp 16..512 MiB), `set_staging_buffer_size()` всегда возвращает `S_OK` (тайтл просит 32 MiB и **останавливается, если вызов провалится**).
- **Куда к нам:** новый `crates/victory-hle/src/modules/dstorage/submit_bench.rs`. **Наши типы уже есть:** `Scheduler` (`dstorage.rs:868`), `Lanes` (`:882`), `Lane` (`:912`), `Command` (`:1688`), `Lanes::submit` (`:1501`). **Отличие:** наша `submit(&mut self, id, early: bool)` принимает дополнительный `early` — бенчмарк нужно адаптировать, фиксируя `early` в обоих вариантах.
- **Механизм бенчмарка (важная методология):** ignored-тест `benchmark_submit_capacity_with_real_commands` гоняет **реальную** `Lanes::submit` с реальными `Command`, реальным scheduler-mutex, батчами **1 / 64 / 4095** чтений; 10 warmup-батчей отбрасываются; репортит element size, retained capacity/bytes, **события роста capacity вектора**, **submit p50/p99** и **mutex-body hold p50/p99**. Каждый enqueue берёт свой лок, Submit — отдельный (границы локов API сохранены). Hold-сэмпл покрывает тело критической секции Submit, **исключая** acquisition/unlock, без конкурирующих workers.
  **Контроль:** скопировать тест на pinned parent tree и вернуть только итерацию `Lanes::submit` к `std::mem::take(&mut lane.unsubmitted)`; тот же toolchain/release/CPU load/batch counts; повторять после остановки всех сборок; репортить **и retained memory, и allocator churn** (оптимизация сознательно сохраняет high-water аллокацию живого lane).
  Док честно ограничивает: «These are scheduler-replay measurements, **not** game FPS, storage throughput, mutex contention under multiple producers, or an end-to-end streaming benchmark».
- **Ожидаемый эффект:** *оценка* — staging 32→64/128 MiB на быстром NVMe уменьшает число submit-раундов; бенчмарк даёт **измеримое** p50/p99 submit и hold **без игры и без GPU** — снова то, что нам нужно при недоступной машине.
- **Риски:** низкие. Бенчмарк — `#[ignore]`-тест, не runtime-путь.
- **Флаг/откат:** не нужен (бенчмарк). `VICTORY_DSTORAGE_STAGING_MB` у нас **уже есть**.
- **Вердикт: ВОЛНА B (только бенчмарк).**

---

#### B16. Байтовые offset-вьюхи через `ID3D12Device15` (`byteviews.rs`)

- **Источник:** `larp-main/crates/larp-gpu/src/byteviews.rs:18-45` — `DEVICE15 = GUID 0x76cff76f_1e9b_4450_8cdc_34f1af788e5b`, `OPTIONS22 = D3D12_FEATURE(65)`, `BYTE_OFFSET = D3D12_SRV_DIMENSION(12)`, `#[repr(C)] Desc` с `D3D12_BUFFER_SRV_BYTE_OFFSET`; `LARP_BYTE_VIEWS=0` → все вьюхи by-element.
- **Куда к нам:** `crates/victory-gpu/src/descriptor/host.rs` (создание buffer SRV), `resource.rs`. У нас **0 хитов** `TryCreateShaderResourceView` / `OPTIONS22` / `Device15`; наш `VICTORY_ALIAS_VIEW` использует **`ID3D12Device10`** (Relaxed Format Casting) — это другой механизм.
- **Механизм:** там, где драйвер репортит `D3D12_OPTIONS22.CreateByteOffsetViewsSupported`, **каждая** buffer-вьюха делается byte-offset'ом вместо by-element. Снимает ограничение «view ending past 4 GiB is refused».
- **Ожидаемый эффект:** *оценка* — корректные вьюхи на больших буферах (>4 GiB диапазоны), меньше fallback'ов и связанных артефактов/промахов. На 16 GB VRAM с плотной субаллокацией это реальный сценарий.
- **Риски:** средние. Требует Agility-runtime (у нас есть) **и** драйвера с `OPTIONS22`; на Win10 системный runtime её не даст → корректный fallback by-element. `LARP_BYTE_VIEWS=0` — bisect-переключатель для `0x887A0005`.
- **Флаг/откат:** `VICTORY_BYTE_VIEWS=0` + GUI (Diagnostics).
- **Вердикт: ВОЛНА B.**

---

#### B17. `nv-profile` — настройка NVIDIA driver shader heap без Profile Inspector

- **Источник:** `larp-main/apps/larp/src/nvprofile.rs` (16.4 KB); CLI `larp.exe nv-profile [--mb 2048|1024] [--remove]`, профиль `"Larp (shader heap)"`, setting **`0x001ABC0F`**; `--mb 1024` для 8–10 GB карт.
- **Куда к нам:** `apps/victory-launcher/` (кнопка/вкладка) или `apps/victory/src/` (CLI-подкоманда). У нас **0 хитов** `0x001ABC0F` / `nv-profile`.
- **Механизм:** создаёт/обновляет драйверный профиль NVIDIA, увеличивающий shader heap; `nv-profile` без аргументов показывает текущее значение **без Admin**, изменение требует Admin.
- **Ожидаемый эффект:** *замер larp* — это их **первый recommended fix** для `exit -2005270523` (`0x887A0005`, GPU Device Removed после loading screen) на NVIDIA. Для нас: дешёвый способ снять класс device-removed на 4080 Super.
- **Риски:** низкие, но требует Admin и пишет в драйверный профиль (обратимо через `--remove`). Не трогает наш код рендера.
- **Флаг/откат:** кнопка «применить / снять» в GUI + лог текущего значения.
- **Вердикт: ВОЛНА B (маленькая, полезная).**

---

### ВОЛНА C — шейдерный компилятор `larp-shader`, `shaders/replace`, HWRT/RayQuery

> **Предусловие:** сначала **B1** (scoped-ключи кэша). Иначе любой пункт Волны C = одноразовый холодный прогрев **25 789** шейдеров на 4080 Super.

---

#### C1. Инвентаризация служебных слотов и регистров — **коллизии подтверждены**

Проверено grep'ом `const SLOT_` / `const USER_` по обоим деревьям.

| Символ | `larp-shader` | наш `victory-shader` | Вердикт |
|---|---|---|---|
| `SLOT_STRIDES` | `255` (`emit/shader.rs:35`) | `255` (`emit/shader.rs:26`) | совпадает, OK |
| `SLOT_STRIDES_COUNT` | `1<<21` (`:37`) | `1<<21` (`:56`) | совпадает, OK |
| `SLOT_MEMORY` | `254` (`:175`) | `254` (`:76`) | совпадает, OK |
| `SLOT_FAULTS` | `253` (`:177`) | `253` (`:78`) | совпадает, OK |
| `SLOT_SHIFTS` | **`253`** (`:65`) | — | **ПРОВЕРИТЬ класс регистра (t/u).** Если совпадает с нашим `SLOT_FAULTS` (u253) → коллизия. Безопасная альтернатива: **246** |
| `SLOT_TABLES` | **`252`** (`:97`) | `SLOT_TABLE_STRIDES=252` (`:31`), `SLOT_MEET=252` (`:90`) | **КОЛЛИЗИЯ** (тот же номер, другое назначение). Безопасная альтернатива: **247** |
| `SLOT_RTAS` | **`248`** (`emit/sites.rs:325`) | — | **СВОБОДЕН у нас** (мы заняли 249–255). Брать как есть |
| `SLOT_RT_COUNTS` | **`252`** (`emit/sites.rs:330`) | `252` занят дважды | **КОЛЛИЗИЯ.** Безопасная альтернатива: **247** (или 246, если не занят `SLOT_SHIFTS`) |
| `USER_MEMORY_BASE` | `0x100` (`:184`) | `0x100` (`:134`) | совпадает, OK |
| `USER_VIEW_ADDRESS` | `0x101` (`:190`) | `0x101` (`:140`) | совпадает, OK |
| `USER_VIEW_BIAS` | `0x103` (`:199`) | `0x103` (`:148`) | совпадает, OK |
| `USER_GROUP_BASE` | **`0x104`** (`:205`) | `USER_ROOT_ADDRESS = 0x104` (`:156`) | **СЕМАНТИЧЕСКАЯ КОЛЛИЗИЯ** — номер тот же, смысл разный. Сначала проверить эквивалентность; если нет — маппить larp'овский на **`0x10d`** |
| `USER_RTAS` | **`0x105`** (`emit/sites.rs:351`) | — | **СВОБОДЕН у нас.** Брать как есть |
| `USER_DISPATCH_THREADS_X` | — | `0x106` (`:162`) | наш, у larp нет |
| `USER_PIXEL_MASK` | — | `0x108` (`:169`) | наш, у larp нет |
| `USER_QUAD_MASK` | **`0x109`** (`:213`) | `USER_GROUPS_X = 0x109` (`:172`) | **КОЛЛИЗИЯ.** Безопасный номер: **`0x10b`** |
| `USER_ZERO` | **`0x10a`** (`:222`) | `USER_GROUPS_Y = 0x10a` (`:175`) | **КОЛЛИЗИЯ.** Безопасный номер: **`0x10c`** |
| `USER_DATA_SPACE` | `0` (`:16`) | `0` (`:9`) | совпадает, OK |

**Свободные номера в нашем дереве** (нет ни одного `const`-объявления): слоты **246, 247, 248**; регистры **`0x102`, `0x107`, `0x10b`–`0x10f`**.

**Ложная тревога, которую нужно отсеять:** в нашем `emit/lower.rs:9603`, `emit/wave.rs:237`, `gfx10/sp3.rs:667`, `emit/crosslane_tests.rs:244` встречается диапазон `0x101..=0x10F` — это **управляющие операнды инструкций `v_permlane`/`row_shl`**, а **не** user-data регистры. Конфликта с `USER_*` нет.

**Правило переноса:** любой новый служебный слот/регистр из `larp-shader` маппить на свободные номера выше, **и** добавлять в наш реестр `sources()`/`scoped_sources()` (B1), **и** покрывать тестом на отсутствие коллизий (у нас уже есть практика таких проверок — `shader_cache.rs:687-706` проверяет полноту списка switches).

---

#### C2. Hardware inline Ray Query + хостовые TLAS/BLAS — наша отложенная **Волна 5B**

- **Источник:**
  - `larp-main/crates/larp-gpu/src/rt.rs` (234 KB) — **реальные хостовые D3D12-структуры**: `GetRaytracingAccelerationStructurePrebuildInfo` (:527), `BuildRaytracingAccelerationStructure` (:546), `D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL` (:521), `D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE` (:530, :1452), гейт **`tier < D3D12_RAYTRACING_TIER_1_1 → warn`** (:226-230), `D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE` (:1748).
    Архитектура (doc-комментарий :1-60): prebuild/build/rehydrate/copy `XboxBvhBuilder.dll` **не вызываются** — вместо них записывается host D3D12 work. Память структур тайтла = буферы слоя (`xmem_alloc_wc_256_or_break` → host buffer в structures' state, тайтлу отдаётся card address). Prebuilt-структуры (rehydrate) живут в `Slab`/`Lease` на 256-байтовых диапазонах. Console packed index format **53** → 16-bit indices, quantised vertex format **16** декодируется проходами слоя.
  - `larp-main/crates/larp-gpu/src/bvh.rs` (18 KB) — хуки `XboxBvhBuilder.dll`.
  - `larp-main/crates/larp-shader/src/emit/rayquery.rs` (26 KB) + `emit/sites/plan.rs` (108 KB) + `emit/sites/table.rs` (82 KB) + `SLOT_RTAS=248` / `SLOT_RT_COUNTS=252` / `USER_RTAS=0x105`.
  - `larp-main/crates/larp-shader/src/bvh.rs` — **всего 4.7 KB** против наших **31.7 KB**: у larp CPU-оракул node-test'а минимален, потому что traversal ушёл в **хостовые структуры**.
  - `larp-main/shaders/replace/trace_shadow_rays.hlsli` (40 KB).
- **Куда к нам:** `crates/victory-gpu/src/dxr.rs` (27 KB, сейчас только «compacted size answer»), `port_rt.rs`, `crates/victory-hle/src/modules/xboxbvh.rs` (у нас `VICTORY_BVH_STUB=1` — заглушка при RT=off), `crates/victory-shader/src/bvh.rs` + `emit/intersect.rs`; новые `crates/victory-gpu/src/rt.rs`, `crates/victory-shader/src/emit/rayquery.rs`, `emit/sites/`.
- **Механизм:** вместо software-BVH traversal в транслированном шейдере — **аппаратные inline ray queries (DXR 1.1)** по структурам, построенным хостовым D3D12. Это ровно то, что наш Мега-пак отложил как «Волна 5B» (`hwrt.rs` 4818 строк + `rayquery.rs` 7590 строк из `victory-nvidia-repo`).
- **Ожидаемый эффект:** *замер из нашего же плана* — «46 ms vs 70 ms software BVH в 1440p Series X» (оценка для `victory-nvidia-repo`). На 4080 Super (Ada, RT-ядра 3-го поколения) и 5090 (Blackwell, 4-го) выигрыш должен быть больше. **Это самый крупный потенциальный GPU-выигрыш во всём аудите** — наш `cardmeter` в тяжёлых RT-зонах 35–43 ms, а главный потребитель `compute 3b471c122be79b3e` = 8.55 ms.
- **Риски:** **высокие.** (1) Требует DXR tier 1.1 — на Win10 через Agility 620 нужно проверить; (2) `SLOT_RT_COUNTS=252` **коллидирует** → маппить на 247 (C1); (3) полная переработка пути структур + lifetime (`Slab`/`Lease`, `Holds`, `range_at`, `title_scratch`) — это наш `shadow.rs`/`resource.rs`/`watch.rs`; (4) **инвалидация кэша** — mitigated через B1 (`rayquery.rs` и `sites/plan.rs` у larp уже в `scoped_sources()`, т.е. **только шейдеры с ray-query сайтами** пересоберутся); (5) наш `VICTORY_RT_SKIP_CONST_GI=1` и `VICTORY_BVH_STUB=1` должны корректно сосуществовать.
- **Флаг/откат:** `VICTORY_HW_RT=1` (opt-in, OFF) + GUI; при tier < 1.1 — честный fallback на software BVH.
- **Вердикт: ВОЛНА C, отдельный крупный этап. Не начинать до B1 и до стабилизации Волн A/B.**

---

#### C3. Scoped-подсистемы транслятора, которых у нас нет как отдельных модулей

| Модуль `larp-shader` | Объём | Назначение (по `lib.rs:40-54` и коду) | Наш аналог |
|---|---|---|---|
| `emit/alike.rs` + `by_hash::ALIKE` | 35 KB | группировка per-hash правил «похожих» шейдеров | нет отдельного модуля |
| `emit/counted.rs` | 8.7 KB | шейдеры с **backward branches** | частично `lower/trips.rs` |
| `emit/halves.rs` | 13.8 KB | wave-half семантика | частично `emit/wave.rs`, `fold.rs` |
| `emit/made.rs` | 27.5 KB | (scoped-учёт созданных сущностей) | нет |
| `emit/lower/perm.rs` | 38 KB | **`v_perm_b32` / `v_movrel*`** | внутри `lower.rs` (не выделено) |
| `emit/bitcode/pairs.rs` | 37 KB | **`Rule::LanePairs`** | `lower/pair.rs` (15.8 KB) — **у нас меньше** |
| `emit/own_bits.rs` | 30.9 KB | **wave64 CS > 32 threads на wave32-хосте** | `emit/own_bits.rs` (36.8 KB) — **у нас больше**, вероятно уже покрыто |
| `emit/sites.rs` + `sites/plan.rs` + `sites/table.rs` | 28 + 108 + 82 KB | сайты (в т.ч. ray-query) и их план/таблица | нет |
| `emit/bitcode/opt.rs` | 74 KB | DXIL-оптимизатор | **`opt.rs` 369 KB — у нас в 5× больше** (Пакет R + Волна 5A). **Мы впереди.** |
| `emit/lower.rs` | 738 KB | lowering | **682 KB + `lower/analysis.rs` 80 KB + `lds.rs` 157 KB** — сопоставимо, у нас есть `lds.rs`/`fold.rs`/`crosslane`, которых у larp нет как отдельных файлов |

**Вывод по C3:** **не переносить модули целиком.** Наш транслятор по объёму и по проработке (`opt.rs` 369 KB vs 74 KB, `lds.rs` 157 KB, `fold.rs` 67 KB, `wave64_tests` 176 KB, `valu_tests` 151 KB) **не беднее**, а местами существенно богаче. Ценность `larp-shader` для нас — **не в объёме кода, а в (а) архитектуре ключей кэша (B1), (б) ray-query пути (C2), (в) нескольких точечных механизмах (C4–C6)**. Перенос `alike.rs`/`counted.rs`/`made.rs` имеет смысл только если найден **конкретный баг или шейдер**, который они чинят, а наш путь — нет. Без такого доказательства это риск регрессии ради регрессии.

---

#### C4. `LARP_SHADER_LOOP_LIMIT` + `LARP_LOOP_REPORT` — per-stage лимиты и диагностика

- **Источник:** `larp-main/crates/larp-shader/src/lib.rs:134` (в `SWITCHES`), `larp-main/crates/larp-gpu/src/shader_cache.rs:57`, `larp-main/crates/larp-gpu/src/loopreport.rs` (4.4 KB); описание `docs/environment-variables.md:155-156`.
- **Куда к нам:** `crates/victory-shader/src/emit/lower/trips.rs`, `emit/mod.rs`, `crates/victory-gpu/src/shader_cache.rs` (`KEYED`), новый `loopreport.rs`.
- **Механизм:** дефолтные лимиты итераций **128 для pixel, 256 для vertex/mesh, 4096 для compute**; diagnostics-сборка может переопределить (`LARP_SHADER_LOOP_LIMIT`, decimal или `0x` hex; `0`/`1048576`/невалидное → stage defaults). `LARP_LOOP_REPORT=1` логирует **хэш шейдера и offset цикла**, когда транслированный цикл упирается в лимит.
- **Ожидаемый эффект:** *оценка* — диагностика «почему шейдер считается вечно / почему TDR». Дополнение к нашему `lower/trips.rs` (освобождение constant-trip циклов от лимита): trips снимает лимит там, где trip-count известен, а loop-report показывает, где он всё ещё сработал.
- **Риски:** низкие. **Оба switch'а обязаны быть в ключе кэша** (у larp они в `SWITCHES`), иначе получим stale-трансляции. У нас `KEYED` уже 54 элемента — добавить два.
- **Флаг/откат:** `VICTORY_SHADER_LOOP_LIMIT`, `VICTORY_LOOP_REPORT=1` + GUI (Diagnostics).
- **Вердикт: ВОЛНА C (дёшево, полезно; требует B1 или явного добавления в `KEYED`).**

---

#### C5. `LARP_MESH_EDGE_FLAGS`

- **Источник:** `larp-main/crates/larp-shader/src/lib.rs:133` (в `SWITCHES`); `docs/environment-variables.md:157`.
- **Куда к нам:** `crates/victory-shader/src/emit/mesh_link.rs`, `emit/lower.rs` (чтение primitive corner).
- **Механизм:** по умолчанию все **10 бит** primitive corner — индекс вершины; при `=1` читаются **9 бит индекса + edge flag**.
- **Ожидаемый эффект:** *оценка* — корректность mesh-шейдеров с edge flags (визуальные артефакты на кромках). Узкий, но реальный фикс, если наш тайтл-build использует edge flags.
- **Риски:** низкие, opt-in, **в ключе кэша**.
- **Вердикт: ВОЛНА C (брать только при подтверждённом артефакте).**

---

#### C6. `LARP_LEAVE_OUT` — ручной пропуск пайплайнов по хэшу шейдера

- **Источник:** `larp-main/crates/larp-gpu/src/pipeline/make.rs:2424-2449`; `docs/environment-variables.md:117`.
- **Куда к нам:** `crates/victory-gpu/src/pipeline/make.rs`, `pipeline/journal.rs`.
- **Механизм:** comma-separated 16-hex-char хэши шейдеров, чьи пайплайны пропускаются; невалидные непустые записи игнорируются и логируются.
- **Ожидаемый эффект:** *оценка* — **ручной** аналог нашего автоматического `VICTORY_PIPELINE_JOURNAL=1` blacklist. Позволяет бисектировать «один плохой шейдер» без пересборки и без ожидания авто-блеклиста.
- **Риски:** нулевые (пропуск = отсутствие эффекта, видно сразу).
- **Флаг/откат:** `VICTORY_LEAVE_OUT=<hash1>,<hash2>` + GUI-поле.
- **Вердикт: ВОЛНА C по расположению, но по риску это A — тривиально и безопасно.**

---

#### C7. `shaders/replace` — оценка механизма и вердикт

**Что это (по `larp-main/shaders/replace/README.md`, прочитан целиком):**
- 117 файлов `<hash>.<stage>.hlsl` (+ `.views`, + `.interface` для нетранслируемых программ), компилируются в `target/shader-replace/<hash>.<stage>.dxil`; profiles `cs_6_6`/`ps_6_6`/`vs_6_6`/`ms_6_6`, entry `main`.
- **Два варианта раскладки дескрипторного хипа:** DXIL на **1 000 000** слотов пишется в корень, на **2 097 152** — в подпапку `heap-2097152/`; loader выбирает по активному размеру хипа и шарит binding declarations. **Если хоть у одного установленного replacement нет usable wide-варианта — весь запуск использует 1 000 000-слотовый хип.**
- `view_heap_layout.hlsli` — null slot, title view limit, shared heap view slot.
- **Главное правило: «you replace the code, not the interface».** Трансляция программы **всё равно выполняется**, и хост строит root signature / user data / binding views **по интерфейсу трансляции**. Replacement может биндить только часть этого интерфейса. Исключение — host-структуры для ray query (декларация рядом с replacement).
- Запрещён `[RootSignature(...)]` — контейнер с `RTS0`-part отвергается.
-Writes — только туда, куда пишет консольная программа (знание о writes берётся из консольного кода).
- `LARP_SHADER_SAVE=<dir>` сохраняет собственный вывод транслятора (`<hash>.<stage>.dxil`) — чтобы увидеть интерфейс до написания replacement.
- `LARP_SHADER_REPLACE=0` — всё как транслировано (bisect для `0x887A0005`).
- Сборка: `apps/larp/build.rs`, **`LARP_DXC_JOBS=<1..16>`** (дефолт `min(cores,4)`), largest-first, каждый `dxc` ≈260 MB пик → дефолт ≈1 GB.

**Вердикт по переносу:**

| Аспект | Решение | Обоснование |
|---|---|---|
| **117 HLSL-файлов целиком** | **SKIP** | Это **параллельное решение** той же задачи, которую наш транслятор решает per-hash правилами (`emit/by_hash.rs`, `lower/*`, `opt.rs` 369 KB). ~30 MB рукописного HLSL, который нужно поддерживать, синхронизировать с раскладкой хипа и валидировать. Наш подход уже даёт эквивалентный результат без внешнего контента. Плюс: перенос создаёт зависимость от **чужой раскладки хипа** (1M/2M), а у нас свои `dynamic_slots_for` (393 216) и `ListViews` (65 536). |
| **Двухвариантность по размеру хипа (1M / 2M)** | **SKIP** | У нас другая модель слотов; прямой перенос сломает наши инварианты дескрипторов. |
| **Механизм «код заменяется, интерфейс — нет»** | **ВЗЯТЬ ИДЕЮ, не код** | Полезный принцип для наших per-hash правил:replacement не должен менять binding interface. У нас это уже фактически соблюдается. |
| **`LARP_SHADER_SAVE=<dir>` (дамп вывода транслятора)** | **SKIP — ДУБЛЬ** | **У нас уже есть, и богаче:** `VICTORY_SHADER_SAVE` (`crates/victory-gpu/src/pipeline.rs:254-260`, пишет `.cdxil` + трансляцию), плюс `VICTORY_EMIT_DUMP` (`apps/victory/src/translate.rs:255`), `VICTORY_DUMP_MATCH` (`:526-541`), `VICTORY_FAIL_DUMP` (`:555`). |
| **`LARP_DXC_JOBS` (bounded parallel DXC, largest-first)** | **ВЗЯТЬ ИДЕЮ (Wave B)** | Наш `crates/victory-gpu/build.rs` (`precompile()`, ~75-96) компилирует **47** внутренних HLSL **последовательным циклом** через `D3DCompile` (FXC), пула нет. Переносим **идею**: ограниченный пул + largest-first + детерминированный порядок ошибок (`build.rs:291-293, 313` у них). Критерий приёмки — `precompiled.rs` побайтово идентичен. |
| **Политика `191ecaed66eea3b1` для Blackwell 616.x–620.x** | **ВЗЯТЬ (B12)** | Реальный фикс `ptxas` OOM, применимый к нашему 5090. Реализовать **нашим per-hash механизмом**, а не через replacement-папку. |
| **`LARP_SHADER_REPLACE=0` как bisect** | **SKIP** | У нас нет replacement-папки; эквивалент — `VICTORY_SHADER_OPT=0` (уже есть). |

---

## 4. Что НЕ брать (Skip list)

| Фича / группа `larp-main` | Причина |
|---|---|
| **F10-меню, `overlay/*`, `settings/{menu,look,share,extra}.rs`, `larp-game/prompts/*`, `locales/` (11 языков), `--lang`/`LARP_LANGUAGE`** | ~400 KB UX-кода. У нас **свой нативный Rust Win32 3-вкладочный GUI-лаунчер** (`apps/victory-launcher`), и по инварианту C#-лаунчеры не нужны. Перенос F10 — огромный рефакторинг без perf-выигрыша. Локализация/ребрендинг — вне цели аудита. |
| **`launchers/`, `configure.cmd`, `series-s.cmd`/`series-x.cmd`, `bin/launch.ps1`, `docs/setup-and-quickstart.md`, `docs/controls.example.ini`** | Инфраструктура распространения LarpCity, не наш путь деплоя (`out/VIctory-FullRT/`, `Start.bat`, `Build-Release.bat`, `verify_deploy.py`). |
| **`mods/` DLL/ASI loader (`apps/larp/src/mods.rs`), `LARP_NO_MODS`, `LARP_HOST_NAME` (winmm proxy), `LARP_TRAINER` (Z-ROX hold page `0x5A52_4F58_0000`), `zip-logs`** | Не perf/стабильность; mod-loading и трейнер — вне scope. `host_name.rs` подменяет имя главного модуля для сторонних модов — нам не нужно. |
| **`LARP_WINE_NO_SPARSE`, `LARP_WORKER_STACK_MB` (64 под Wine), `LARP_GUARD_HOT` default-on-Wine, `LARP_PIPELINE_BLOBS=0` (RADV corruption #732), все vkd3d-proton пути** | Только Linux/Wine/Proton. Наш инвариант — Win10/Win11 native. (`GUARD_HOT` сам по себе можно попробовать на Win10 — см. B10, но **не** с их дефолтом.) |
| **`LARP_HEAP_FIRST_LANE`, `LARP_COMPILER_GUARD`, `LARP_NO_LIVE_QUADS`, `LARP_ANTILAG2`, `LARP_AMD_GLASS_PREPASS`, `LARP_LOOP_EXIT`, `LARP_EVEN_PACING`** | AMD-only (RDNA 2/3/4), гейтятся `is_amd()`. Наше целевое железо — NVIDIA. |
| **`LARP_TEXTURE_AT_CACHE`** | **Их собственный Windows-замер показал отсутствие стабильного улучшения 1% low в GPU-bound сцене** (`docs/environment-variables.md:176`, ссылка на PR #1279). У нас уже есть TLS-кэши (`raw_view_cached` 256 слотов, `ListViews`, `LOCAL_SHAPES`). Цена — до ~1 MiB на записывающий поток. |
| **`LARP_COPY_MEMO`** | Валидировано **только на Linux (Proton/vkd3d-proton) + RTX 5090**; native Windows D3D12, AMD, Intel **не проверены** (`environment-variables.md:177`). |
| **`LARP_REFLEX_SLEEP=0`** | «native Windows untested»; skip pre-tick sleep держит ~1 лишний кадр в очереди на хосте — трейд латентности на overlap. Не наш приоритет (нам важны `victory-submit`/`victory-thin` задержки). |
| **`LARP_MEMORY_ORPHANS` по умолчанию ON** | Experimental (#468), «no run in the world has been checked for yet» — визуальный риск. Только opt-in (B9). |
| **`LARP_QUAD_PREWARM` по умолчанию ON** | «guessing variants caused real creations on warm starts» (#109). Только opt-in (B5). |
| **`LARP_KEEP_GRAPHICS_PIPELINES` (полная retention)** | Требует 64 GB+ RAM и держит **все** warmed PSO. Нам достаточно **hot-subset** `drawn-pipelines.txt` (B2) — дешевле по RAM при том же эффекте на хитчи. |
| **`LARP_PIPELINE_BLOBS_MEMORY_MB` (1024 MiB in-memory blobs)** | Актуально только когда **нет** дисковой папки blobs (native adapter/driver identity недоступен). У нас identity есть (`pipeline/library.rs`, per-adapter/driver scoping) → не нужно. |
| **`LARP_CAPTURE`/`LARP_DUMP_TARGETS`/`LARP_PIX`/`LARP_PIX_MARKERS`/`LARP_NAME_OBJECTS`/`LARP_RT_WHOLE`** | У нас уже есть `VICTORY_CAPTURE*`, `capture.rs`, `replay/` (480 KB — **богаче**, чем их capture), DRED с режимами `light`/`faults`. PIX-интеграция — можно взять позже как отдельную задачу, но это не апгрейд производительности. |
| **`LARP_HDR`/`LARP_HDR_MAX_NITS`/`LARP_HDR_PAPER_WHITE`, `LARP_EXPOSURE`, `LARP_DARK_TITLE`, `LARP_SKIP_INTRO`/`LARP_SKIP_BINK`, `LARP_HUD_PLACEMENT`/`LARP_HUD_SCALE`, `LARP_STRETCH`, `LARP_NO_TEARING`, `LARP_DISPLAY_MODE`** | UX/визуальные настройки. Частично у нас есть (`VICTORY_FIT_BARS`, `compose.rs`, ultrawide/16:10, `dpi_aware()`). HDR10 — отдельная фича, не оптимизация; брать только по запросу пользователя. |
| **`LARP_MOUSE_*`/`LARP_WALK_*`/`LARP_ADS_SENS`/`LARP_FLIGHT_MOUSE`/`LARP_MAP_MOUSE`/`LARP_FIRST_PERSON`/`LARP_DS_*`/`LARP_PROMPTS`/`LARP_KEYBOARD_DRIVING`/`LARP_VEHICLE_AUTO_CENTER`/`LARP_LMB_MELEE`/`LARP_STICK_DRAG_RANGE`, `mapmouse.rs`, `vehicle.rs`, `firstperson.rs`, `rainrange.rs`, `spatial_fallback.rs`, `mousehook.rs`, `gameinput/{mouse,playstation,haptics,ps5_trigger,touchpad,sdl,script}.rs`** | Огромный блок геймплейного ввода (~700 KB). У нас уже есть `VICTORY_RAW_KEYS` + DualSense/DS4 raw HID. Остальное — **игровые удобства, а не оптимизации**; перенос потребует хуков тайтла, специфичных для их билда 1.0.2.1. Вне цели аудита. |
| **`LARP_DSP_REVERB=0`** | Меняет звук (bypass convolution reverb) — диагностический switch, не фикс. У нас `dsp` atomic race уже исправлен. |
| **`LARP_TITLE_MEMORY=title|process`** | Меняет то, что `XMemGetWorkingSetStatistics` говорит тайтлу. Может повлиять на его поведение при pressure — **рискованно и не нужно**: наш `VICTORY_SHARED_PRESSURE`/`VICTORY_COMMIT_GROWTH` решают ту же задачу честнее. |
| **`LARP_ALLOW_NO_RT`** | Запуск на DXR tier 0.0 GPU с ожидаемыми сталлами/крашами. Наши целевые GPU — tier 1.1+. |
| **`LARP_NO_ADVISOR`, `advisor.rs` (XMP/EXPO warnings)** | Косметика старта. |
| **`VICTORY_SLOTS_BITMAP=1`, `VICTORY_ALIAS_TARGETS=1`, `VICTORY_PORT_CONSTANTS=1` на NVIDIA, `VICTORY_SEND_CHANGED=1`, агрессивный `VICTORY_UPLOAD_QUEUE>0` на Win10** | Уже отклонены нами (Раздел 5 прогресс-отчёта). **В `larp-main` нет принципиального исправления их корневой причины** — проверено: соответствующих механизмов/фиксов не найдено. Повторно не предлагать. |
| **Внешний `victory-profile` / вынос встроенных таблиц** | У `larp-main` **тоже нет** такого крейта (в `Cargo.toml` только `larp-core/pe/loader/hle/gpu/shader/formats/pipeline/game/tracy`) — т.е. брать нечего, наш инвариант сохранён. |
| **`tools/pr-groups`, `docs/backlog-maintenance.md`, `AGENTS.md`-процессы, `.github/workflows`** | Организационная инфраструктура их GitHub-проекта, не код. |

---

## 5. Рекомендуемый порядок внедрения (параллельные треки)

### 5.1. Зависимости

```
B1 (scoped-ключи кэша)  ──►  ВОЛНА C (любая правка victory-shader)
                        └─►  B3 (warm-manifest)  ──►  B2/B4/B5/B6 (pipeline residency/wait)
A1 (NVAPI CVV)          ──►  A2 (residency tiers: Elevated для CVV)
B13 (tracy + tools)     ──►  все A/B-замеры (делать рано, ускоряет остальные треки)
B7 (stripes + bench)    ──►  A6 (view mirror) — оба в descriptor/host.rs, один трек
C7 (DXC_JOBS → наш build.rs) ──►  B12 (Blackwell shadow policy)
```

### 5.2. Треки, непересекающиеся по файлам

| Трек | Содержание | Файлы (наши) | Конфликты |
|---|---|---|---|
| **T0 — Инфраструктура замеров** | B13 (tracy + `tools/frame-report` + `tools/measure`), B7-бенчмарк (`tools/descriptor_locks.rs`), B15-бенчмарк (`dstorage/submit_bench.rs`), C7 (bounded parallel pool в `build.rs`) | **новые** `crates/victory-tracy/`, `tools/`, `dstorage/submit_bench.rs`; `crates/victory-gpu/build.rs` | `build.rs` пересекается с **T5** → T0 делает пул компиляции, T5 делает ключи; **сериализовать** |
| **T1 — VRAM / Win10-память** | **A1** (NVAPI CVV), **A2** (residency tiers), **A3** (host RAM floor), B8 (kept mips / texture detail), B16 (byte views) | **новый** `crates/victory-gpu/src/nvapi.rs`, **новый** `residency_priority.rs`; `host.rs` (**регион памяти** `:459-511`, `:1179-1205`-аналог, `:15844-15900`), `tilepool.rs`, `shadow.rs` (GPU_UPLOAD-сайты), `residency.rs`, `texture.rs`, `texback.rs`, `pool.rs`, `descriptor/host.rs` (buffer SRV) | **`host.rs` делит с T3**; **`descriptor/host.rs` делит с T2** → T1 берёт только создание buffer-вьюх, T2 — горячий путь; **сериализовать правки `host.rs`** |
| **T2 — Дескрипторы / таблицы** | **A6** (view mirror), **A7** (fast heap tables), **B7** (stripes), C1 (реестр слотов + тест на коллизии) | `crates/victory-gpu/src/descriptor/host.rs`, `descriptor.rs`, **новый** `descriptor/host/stripes.rs`, `draw.rs` (`heap_buffers`/`view_shifts`) | `draw.rs` может делить с T3 → T2 берёт `heap_buffers`/`view_shifts`, T3 — submit-путь |
| **T3 — Сабмит / списки / копии** | **A4** (release_held + reaper), **A5** (list reuse), **A8** (skip untouched), **A9** (copy batch) | `crates/victory-gpu/src/list.rs`, `host/send.rs`, `host.rs` (**регион сабмита** `:11126`-аналог, `:8081`-аналог, `:1620-1770`-аналог), `queue.rs`, `copystat.rs`, `land.rs` | **`host.rs` делит с T1** → строгая очерёдность коммитов в `host.rs` |
| **T4 — Pipeline cache / warm** | **B2** (drawn pipelines), **B3** (warm manifest), **B4** (wait budget), **B5** (quad variants), **B6** (RAM-aware workers), **C6** (leave out), B17 (nv-profile) | `crates/victory-gpu/src/pipeline/{make,known,library}.rs`, **новый** `pipeline/manifest.rs`, `apps/victory/src/warm.rs`, `caches.rs`, `apps/victory-launcher/src/{config,ui,runner}.rs` | GUI-лаунчер делит со **всеми** треками → **вынести добавление флагов в отдельный финальный проход** |
| **T5 — Ключи шейдерного кэша** | **B1** (sources/scoped/aux + `rules_for` + тесты) | `crates/victory-shader/src/lib.rs`, `crates/victory-gpu/build.rs`, `lockfile.rs`, `crates/victory-gpu/src/shader_cache.rs` | **Блокирует T9.** Делать **до** любой правки транслятора |
| **T6 — HLE: аудио / waits / crash** | **A10** (audio lock), **A11** (stacks at kill / watchdog), **A12** (wait spin), **A13** (agility off), B15 (staging override) | `crates/victory-hle/src/modules/{audio,kernel,dstorage}.rs`, `crates/victory-loader/src/crash.rs`+hooks, `apps/victory/src/{agility,run}.rs` | практически не пересекается ни с кем |
| **T7 — Диагностика GPU** | **B14** (Aftermath), B9 (memory orphans, opt-in; **сначала locate-шаг** — у нас 21 хит `IDLE_FRAMES` вне `memory.rs`). **B10 (guard hot) — ДУБЛЬ, уже есть** | **новый** `crates/victory-gpu/src/aftermath.rs`, `tdr.rs`, `faultbook.rs`, `book.rs`, `memory.rs`, `shadow.rs` | `shadow.rs` делит с T1 → T7 берёт только orphans-регион |
| **T8 — FG / апскейлеры** | **B11** (FG pace made), B12 (Blackwell shadow policy — после C7) | `crates/victory-gpu/src/streamline.rs`, `streamline/{plan,fg_rect,gate,fsr}.rs`, `pipeline/journal.rs` | не пересекается |
| **T9 — Транслятор (Волна C)** | C4 (loop limit/report), C5 (mesh edge flags), C2 (HWRT/rayquery — **отдельный крупный этап**) | `crates/victory-shader/src/emit/*`, `lib.rs`, `crates/victory-gpu/src/dxr.rs`, `port_rt.rs`, `crates/victory-hle/src/modules/xboxbvh.rs`, **новые** `rt.rs`, `emit/rayquery.rs`, `emit/sites/` | **Только после T5.** C2 — отдельная веха, не смешивать с C4/C5 |

### 5.3. Практическая очерёдность

1. **Спринт 1 (параллельно, без конфликтов):** **T0** (инфраструктура замеров) + **T6** (HLE: A10/A11/A12/A13/B15) + **T2** (A6/A7/B7/C1).
   *Почему так:* T0 даёт измеримость **без GPU и без игры** (`descriptor_locks`, `dstorage submit_bench`, frame-report/measure) — это критично, пока тестовая машина одна и доступна редко. T6 и T2 полностью disjoint.
2. **Спринт 2:** **T5** (B1 — ключи кэша, одноразовая смена штампа) → затем **T4** (B2/B3/B4/B5/B6/C6/B17).
   *Почему так:* B1 меняет `build()` и штамп; делать это **до** накопления новых шейдерных правок, чтобы не платить за инвалидацию дважды. T4 зависит от B1 (манифест должен переиспользовать scoped-трансляции).
3. **Спринт 3 (сериализовать `host.rs`):** **T1** (A1 → A2 → A3 → B8 → B16), затем **T3** (A4 → A5 → A8 → A9).
   *Почему так:* A1 (CVV) — максимальный Win10-выигрыш и предусловие для A2 (Elevated-тир для CVV). T3 трогает тот же `host.rs`, поэтому строго после T1. A9 (copy batch) — последний, т.к. рискует задеть `sync_bake`/`ahead::drain`.
4. **Спринт 4 (параллельно):** **T7** (B14/B10/B9) + **T8** (B11/B12).
5. **Спринт 5:** финальный проход **GUI-лаунчера** — все новые флаги одним коммитом (`apps/victory-launcher/src/{config,ui,runner}.rs`), чтобы не было 10 конфликтов в `ui.rs`.
6. **Отдельная веха:** **T9 / C2** (HWRT + rayquery) — только после стабилизации Волн A/B и **обязательно** после B1. C4/C5 можно взять раньше как дешёвые диагностики.

### 5.4. Обязательные проверки для каждого трека (наши инварианты)

- `cargo clippy --workspace --tests -- -D warnings` и `--all-features` — **0 предупреждений**.
- Живые GPU-тесты с `VICTORY_D3D12_DEBUG=1 --test-threads=1` (у нас 718/718 в NVIDIA heap mode) + D3D12 Debug Layer **0 ошибок**.
- **Не трогать:** `MAX_VIEW_BUCKETS=4`, `SPREAD_CHUNK=64 MiB`, `VICTORY_UNDER_THREADS=8`; `VICTORY_NARROW_*` + `BarScratch`; `ListViews` 65 536 + `view_gen` + `SharedTables` (`RwLock`) + `raw_view_cached` + lock-free `kept_raw`; `CARD_COMPARE_BATCH` + Copy Engine `sync_bake` (`ahead::drain()`); динамический Agility SDK 620; встроенные BCPack-таблицы и встроенные патчи.
- **Слоты:** любой новый служебный слот/регистр — по таблице C1 (свободны **246, 247, 248** и **`0x102`, `0x107`, `0x10b`–`0x10f`**), + тест на отсутствие коллизий.
- **Кэш:** после T5 — новый штамп; старую папку `shaders/t-a42ba4728dacddc4` сохранить до подтверждения стабильности нового кэша, затем `victory caches --delete`.
- **PowerShell 5.1:** никаких `&&`; UTF-8 без BOM.
- **Деплой:** `verify_deploy.py` (PE/экспорты/манифест/CRLF), `D3D12\D3D12Core.dll` рядом с exe, `subsys=3` + `agility=True` для игровых бинарников, `subsys=2` + `comctl6=True` для лаунчера.

---

## Приложение. Сводка приоритетов

| # | Находка | Волна | Главный выигрыш | Риск | Стоимость |
|---|---|---|---|---|---|
| A1 | NVAPI CVV (`nvapi.rs`) | A | **Оживляет GPU_UPLOAD/tilepool на Win10 + 4080S** | низкий | ~250 строк + wiring |
| A2 | Residency tiers (`residency.rs`) | A | Меньше eviction-сталлов на 16 GB | низкий | ~330 строк |
| A3 | Host RAM floor | A | Нет `E_OUTOFMEMORY` при низком resident RAM | очень низкий | ~30 строк |
| A4 | release_held + reaper | A | `copies`/`copying back`, submit-спайки | низкий-средний | ~150 строк |
| A5 | list reuse | A | **`rst + cls` 17–19 ms** | низкий | ~60 строк |
| A6 | view mirror | A | **`mk_lmiss` 71 ms / `roots` 18.5 ms** | низкий | ~120 строк |
| A7 | fast heap tables | A | **`tbl_hit` 37 ms** | очень низкий | ~40 строк |
| A8 | skip untouched lists | A | `victory-submit` | средний-низкий | ~40 строк + guards |
| A9 | copy batch | A/B | **`copies` 11.6 ms** | средний | ~150 строк |
| A10 | audio lock | A | Нет треска в длинных сессиях | очень низкий | ~60 строк |
| A11 | stacks at kill / watchdog | A | **Диагностика зависаний без отладчика** | нулевой | ~50 строк |
| A12 | wait spin | A | Латентность пробуждения | средний (CPU) | ~70 строк |
| A13 | agility off switch | A | Бисекция `0x887A0005` | нулевой | ~15 строк |
| **B1** | **Scoped-ключи кэша** | **B** | **Снимает блокер «25 789 шейдеров» для всей Волны C** | средний | ~200 строк + тесты |
| B2 | drawn-pipelines residency | B | Нет first-use хитчей при езде | низкий-средний | ~150 строк |
| B3 | warm-manifest | B | Быстрый тёплый старт | средний | ~250 строк |
| B4 | pipeline wait budget | B | Нет хитчей **без** слома волос/неба | средний | ~80 строк |
| B5 | quad variant wait/prewarm | B | Нет 0.3–1.8 с фризов на fade-in | низкий | ~60 строк |
| B6 | RAM-aware workers | B | Быстрее холодный прогрев | низкий-средний | ~80 строк |
| B7 | descriptor stripes + bench | B | **`mk_lhit` 34.8 ms**, измеримо без GPU | низкий-средний | ~80 + 120 строк |
| B8 | kept mips / texture detail | B | **Прямой рычаг на 16 GB VRAM** | визуальный | ~100 строк |
| B9 | memory orphans | B | Host-RAM в длинных сессиях | визуальный, unverified | ~80 строк |
| B10 | guard hot — **ДУБЛЬ, уже есть** (`watch.rs:2889, 4168`) | — | — | — | 0 (только A/B-подбор значения) |
| B11 | FG pace made | B | **Ровный pacing DLSS FG 2x на 4080S** | низкий-средний | ~80 строк |
| B12 | Blackwell shadow policy | B | Нет `ptxas` OOM на 5090 / 617.42 | средний | ~60 строк |
| B13 | tracy + frame-report + measure | B | **Измеримость и A/B-доказательства** | нулевой | ~16 KB + Python |
| B14 | Aftermath | B | Имя шейдера при TDR/device removed | низкий | ~17 KB |
| B15 | dstorage **submit-бенчмарк** (staging-override — дубль) | B | I/O submit p50/p99, измеримо без GPU | низкий | ~60 строк |
| B16 | byte-offset views (Device15) | B | Корректные вьюхи >4 GiB | средний | ~7 KB |
| B17 | nv-profile | B | Снятие `0x887A0005` на NVIDIA | низкий | ~16 KB |
| C1 | Реестр слотов + коллизии | C | **Предохранитель для всей Волны C** | — | таблица + тест |
| C2 | HWRT / inline ray query | C | **Крупнейший GPU-выигрыш (46 vs 70 ms)** | **высокий** | очень крупный этап |
| C4 | loop limit / report | C | Диагностика TDR/вечных циклов | низкий | ~60 строк |
| C5 | mesh edge flags | C | Корректность mesh-кромок | низкий | ~30 строк |
| C6 | leave out | C | Ручная бисекция плохого шейдера | нулевой | ~30 строк |
| C7 | Bounded parallel pool в `build.rs` (SHADER_SAVE — дубль) | B | Быстрее сборка, детерминированный лог | низкий | ~80 строк |
