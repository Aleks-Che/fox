# Отчёт о проделанной работе: порт на Windows 10 и оптимизации GTA 6 (`victory`)

- **Дата фиксации:** 2026-12-09
- **Репозиторий / ветка:** `c:\work\git\my-repos\fox`, ветка `windows10`
- **Текущий коммит (`HEAD`):** `04cf5c8` (`perf(gpu): reduce descriptor, streaming, and submission stalls`, рабочее дерево чистое)
- **Главная цель:** выйти на стабильные **40+ базовых FPS (`<= 25.0 ms/кадр`)** в тяжёлых городских сценах (`8 000–11 500 draws/frame`) при **нуле визуальных регрессий**, **нуле статтеров/фризов** и **без инвалидации тёплого кэша шейдеров** (`25 789` шейдеров в `cache-pareto`).
- **Строгое правило по кэшу:** `crates/victory-shader` **не редактируется** без явного решения (любое изменение в нём требует перекомпиляции всех 25 789 шейдеров).

---

## 1. Стенд, на котором велась работа и замеры

- **ОС:** Windows 10 Pro 22H2 (19045, WDDM 2.7), D3D12 Agility SDK `620`
- **CPU:** AMD Ryzen 9 9950X (16 ядер / 32 потока)
- **GPU:** NVIDIA GeForce RTX 5090 32 GB (бюджет VRAM `24 699 MB`), MSI MPG X870E CARBON WIFI (BIOS `1.A23` от 20.01.2025)
- **Базовый профиль запуска (`out/VIctory-FullRT/victory-launcher.toml`):**
  - `console = "series-x"`, `resolution = "r1440p"` (`2560x1440`, рендер `1706x960` при `dlss_mode = "quality"`), `full_rt = false`
  - `ambient = "constant:0.55"`, `ambient_air = "0.4"`, `hair = true`, `wc_no_back = true`, `early_depth = true`, `thin_lists = true`, `all_mips = true`, `skip_defrag_haze = true`, `card_windows_mb = 1024`
  - `extra_env = "VICTORY_RT_SKIP_CONST_GI=1; VICTORY_NARROW_UAV_BUF=all"`
  - *(Примечание: во время диагностики чёрных экранов в `victory-launcher.toml` были временно выставлены `dlss_mode = "off"` и `framegen = "off"` — перед тестами на другой машине нужно вернуть нужные настройки.)*

---

## 2. На чём остановились прямо сейчас

1. **Пакет AN полностью реализован, закоммичен (`04cf5c8`), проверен тестами и выложен в `out/VIctory-FullRT/`:**
   - `crates/victory-shader` не затронут (`git diff` пуст — тёплый кэш 25 789 шейдеров сохранён).
   - `cargo clippy -p victory-gpu -p victory-launcher --tests -- -D warnings` и `--all-features --tests -- -D warnings`: **0 предупреждений**.
   - Живые GPU-тесты на RTX 5090 с `VICTORY_D3D12_DEBUG=1` (`--test-threads=1`): **355 / 355 passed**, 0 ошибок D3D12 Debug Layer (включая новые тесты на `raw_view_cached`, per-texture `view_gen` без сброса буферов и `SharedTables::used_shared`).
   - Все 3 релизных бинарника собраны, синхронизированы и прошли проверку PE/экспортов/манифеста/CRLF (`verify_deploy.py` — OK):
     - `out/VIctory-FullRT/victory-3d-rtx-pareto-residency.exe` — SHA256 `4435CE3FAF8434A7880B766036F3561C8323046069669267C567B5A6AD9E64D3` (`subsys=3`, `agility=True`)
     - `out/VIctory-FullRT/victory-diag.exe` — SHA256 `F0F684D12A60AA6E65519E421D31725890F3FE71C11263D099617EF9AFA5BB67` (`subsys=3`, `agility=True`)
     - `out/VIctory-FullRT/VIctory-Launcher.exe` — SHA256 `7B1A91EC592F6AF4290A524DADDA27D7A00140830EDF27A3B0AB43252DB54E2F` (`subsys=2`, `comctl6=True`)
2. **Первичные цифры Пакета AN успели зафиксироваться в 15-секундном геймплейном логе (`04.12 10:08:56–10:10:05`, до аппаратного сбоя):**
   - **0 `WARN`/`ERROR`** в геймплее;
   - **26.3 fps (`38.1 ms/кадр`)** в тяжелейшей сцене **`10 888 draws/frame`** (без DLSS/FG, нативное 1440p);
   - `cardmeter` (GPU): **`28.3–29.4 ms`** (`220–246` списков/кадр);
   - `asking`: упал с `31.4 ms` (AM) до **`20.3–22.3 ms`**;
   - `roots`: упал вдвое — с `36.3 ms` (AM) до **`18.5 ms`**;
   - `tbl_hit`: упал с `49.0 ms` (AM) до **`37.1 ms`**;
   - `tbl_make`: упал с `147.3 ms` (AM) до **`122.8 ms`** (`cbv 14.9`, `lhit 34.8`, `lmiss 71.1`, `read 6.5`, `null 0.0`);
   - `VICTORY_THIN` (суммарно по потокам): упал с `~361 ms` (AM) до **`257.7–289.3 ms`** (`max list` = `32.3–36.5 ms` на ~9 500 вызовов).
3. **Почему тестирование на основной машине приостановлено:**
   - Начиная с `03.12 19:44` (ещё на Пакете AM) и далее на драйверах `581.80` и `617.42` (в т.ч. без игры) видеокарта стала выпадать с шины PCIe с ошибкой `nvlddmkm` ID 14 (`PCIE REORDER / PCIE P2PREQ, Uncorrectable SRAM Error`) → `BusReset TDR` → BSOD `0x116` / чёрный экран.
   - Физический осмотр подтвердил **оплавление 16-pin разъёма питания (12V-2x6 / 12VHPWR) на видеокарте**.
   - Повторный короткий запуск `05.12 15:36` завершился `device removed` на входе в мир. Дальнейшие живые прогоны будут выполняться на **другой машине**, поэтому перед следующим тестированием имеет смысл подготовить крупный пакет новых оптимизаций, полностью покрытых юнит-/D3D12-тестами и отключаемыми флагами.

---

## 3. Полная хронология сделанного (27.11.2026 – 05.12.2026)

### Этап 1. Совместимость с Windows 10, инфраструктура и визуальные исправления (27–28.11)
- **`c3be969`:** Включена поддержка Shader Model 6.6 на Windows 10 через D3D12 Agility SDK 620 (экспорты `D3D12SDKPath` / `D3D12SDKVersion`).
- **`29f1580`:** Подключён аллокатор `mimalloc` и кэширование состояния D3D12 на host-пути.
- **`5b14107`:** Фоновая компиляция пайплайнов и ограниченные ожидания компиляции.
- **`360e693`:** Исправлены артефакты Ray Tracing на NVIDIA.
- **Инфраструктура:** созданы `Start.bat` (автопроверка и автопрогрев кэша), `Build-Release.bat`, `01-Prof-FullRT.bat`, `02-Prof-NoRT.bat`, `03-Prof-RTStamps.bat`, `Profile-GPU.cmd` и нативный GUI-лаунчер `VIctory-Launcher.exe` (`apps/victory-launcher`).
- **Исправленные и подтверждённые пользователем визуальные баги:**
  - Прозрачные участки и отсутствующие слои/текстуры;
  - Пересветы сцены (подобран `VICTORY_AMBIENT=constant:0.55`, `ambient_air=0.4`);
  - Исчезающие волосы (`hair = true`);
  - Чёрные маски на лицах NPC;
  - Некорректные отражения света от глаз и очков;
  - Позже в **Пакете AI** (03.12) — исправлена регрессия чёрных/прозрачных дверей машины Джейсона.

### Этап 2. Пакеты A–F — прорыв из 2–9 FPS и победа над утечкой 30 ГБ VRAM (29.11)
- **Пакеты A + B:** исправлен шторм текстур и утечка VRAM (~30 ГБ → норма), добавлен пул `texback`, `shared_uploads`, `VICTORY_LEVELS_ON_DEMAND`.
- **Пакет C:** `SLOT_FAULTS` перенесён из PCIe `shared_buffer` в `DEFAULT` VRAM (`uav_buffer`) с 4-слотовым readback-кольцом; добавлен AVX2 `digest`. FPS в открытом мире с Full RT вырос ~3× (`2.4–3.6 → 8.0–10.2 FPS`).
- **Пакеты D, E, F (`6c7b9d6`, `6089002`, `471b9a6`, `d999a32`):** первые глубокие CPU-оптимизации командных списков и сабмита, исправления NVIDIA Wave32/Blackwell/Full RT, включены `VICTORY_EARLY_DEPTH=1` и `LdsOrder`.

### Этап 3. Пакеты G–R — разгрузка `victory-submit`, порт из `foxhound`, Wave32 компилятор (30.11)
- **Пакеты G + H (`1a2c305`):** нулевые статтеры по умолчанию, `half_meet`, Copy Queue DMA (`host::upq`), `compare_coalescing`, `indirect::merge`, `VICTORY_THIN`, автопрогрев кэша из лаунчера, GPU-профайлер по аппаратным таймстемпам.
- **Пакеты I + J (`1726131`):** перенесены 7 крупных оптимизаций из ветки `foxhound`, добавлен `VICTORY_AMBIENT_SPECULAR=1` (для качественной картинки при выключенном RT), глубокая CPU-оптимизация `victory-submit` (`55–71 → 36–37 ms`), выход на **26.4 FPS** в средних сценах.
- **Пакеты K–O (`943a305`, `d0d4d90`, `07c5614`):** `defer_refresh` слияние по shadow, обнуление лишних `raw twins` на NVIDIA, дальнейшая разгрузка `victory-submit` (`40–48 → 26.4–32.3 ms`), в городе **24.3–30.7 FPS**.
- **Пакеты P + Q (`fd4149e`, `19175af`):** чистка `sync` / `card_steps` / `guards` / `MakeResident`, снят подробный GPU-рентген по шейдерам. Откачен нестабильный Slice P2 (`victory-card-sync`).
- **Пакет R (`aaae54e`):**
  - Портирован крупный блок оптимизаций транслятора шейдеров `crates/victory-shader` под NVIDIA Wave32 (`OPT=447`, `LICM`, alias-aware `LOADS` forwarding/DSE, Wave64→Wave32 folding, `lds.rs`, `pair.rs`, `fold.rs`, `crosslane`, `water_tile_append`).
  - Устранён конвой на `GUARDS.write()` при стриминге (`watch.rs`).
  - После этого коммита прогрет и заморожен кэш из **25 789 шейдеров**; все дальнейшие пакеты (`S..AN`) не касались `crates/victory-shader`.

### Этап 4. Пакеты S–AF — Enhanced Barriers, `NARROW_*`, стриминг, выход GPU на 40–44 FPS (01–02.12)
- **Пакеты S–U (`921b8ab`, `7950220`):** ожидание `GUARDS` упало с `13.6–30.9 ms` до **`0.0 ms`**, ложные readback'и сократились почти вдвое (`354 → 214` кусков, 92% с реальными изменениями), `submitting thread` ускорился до `22.7 ms`, исправлен белый экран после U (`27.8–30.1 FPS`).
- **Пакеты V–Z (`20268aa`):** `VICTORY_ASK_SPREAD=1`, ускорение синхронизации хипов/загрузок, стабильный город `25.6–27.9 FPS` (до `34–35 FPS` в лёгких зонах).
- **Пакеты AA–AC (`6b7123e`):**
  - Внедрены суженные Enhanced Barriers (`VICTORY_NARROW_TEX`, `VICTORY_NARROW_WAR`, `VICTORY_NARROW_INDIRECT`) и per-resource UAV-барьеры (`VICTORY_NARROW_UAV_BUF=all`).
  - Найдены и исправлены причины белого экрана в `NARROW_WAR`/`NARROW_TEX`, покрыто тестами (`10 260` проверок Enhanced Barriers на живой GPU).
- **Пакеты AD–AE:**
  - Ускорение резиденси/стриминга при езде по городу;
  - В связке с `VICTORY_RT_SKIP_CONST_GI=1; VICTORY_NARROW_UAV_BUF=all` получен **ключевой прорыв по GPU**: время RTX 5090 (`cardmeter`) упало с `30.5–37.1 ms` до **`22.4–25.5 ms` (40–44 FPS по GPU даже на `10 082 draws/frame`)**; в городе на 8–8.6k draws получено **31.9–33.4 FPS** (пик **35.8 FPS**).
- **Пакеты AF → AG:** в AF проявилась просадка FPS и разовые артефакты — причина найдена и полностью откачена в AG (вернулась чистая картинка и `23.1–27.5 ms` GPU).

### Этап 5. Пакеты AH–AN (`04cf5c8`) — снятие CPU-стен `VICTORY_THIN`, дескрипторов и `is_bake` (02–05.12)
- **Пакеты AH → AI:**
  - Исправлен баг **чёрных/прозрачных дверей машины Джейсона** (исчерпание и дроп динамических слотов дескрипторов + `copy.grown` async-upload переведён в безопасный режим с partial-mip guard).
  - Пользователь подтвердил на прогоне AJ: с дверью и картинкой всё идеально.
- **Пакеты AJ → AK:**
  - Добавлен детальный профайлер внутри `VICTORY_THIN` (`ops`, `draw`, `max list`), который точно вскрыл **103 спайка `pipe = 49–194 ms`** (каждые ~3 сек) и стоимость `tbl_dyn` / `tbl_flush` / `tbl_make`.
- **Пакет AL:**
  - Спайки `pipe >= 30 ms`: `103 → 0`;
  - `drw.tbl_dyn`: `10.4–14.2 ms → 0.7 ms` (ускорение в 15–20×);
  - `drw.tbl_flush`: `20.1–35.5 ms → 5.4 ms` (ускорение в 4–6.5×);
  - `gpu_ms` (синхронные ожидания GPU): медиана **`0.0 ms`**, `0` дропов слотов дескрипторов;
  - Результат по логу (25 окон геймплея): медиана **28.0 fps** (минимум `23.9 fps`, лёгкий город `30.8–35.3 fps`).
- **Пакет AM:**
  - `texture_slots_due_for_bake` (ограничение очереди бэйка в открытом мире при сохранении полной точности на экране загрузки);
  - Разделение `HostList::epoch` и `HostList::buf_epoch` (первый read-only `Entry::Vacant` в `transition`/`settle` больше не сбрасывает 6 кэшей списка);
  - Расширение `ListViews` до `65 536` слотов с персистентным `views.made` + 512-слотовый direct-mapped `CbvStage` с линейным fallback;
  - `classify_landed_runs` в `shadow.rs` (один лок `self.landings` + параллельная обработка через `wide_each`);
  - Детальный саб-профайлер `mk [cbv, lhit, lmiss, read, null]` внутри `tbl_make`.
- **Пакет AN (`04cf5c8`, текущий `HEAD`):**
  - Откат ядерной регрессии `asking` в `watch.rs` и `config.rs`: `MAX_VIEW_BUCKETS = 4`, `SPREAD_CHUNK = 64 MiB`, `VICTORY_UNDER_THREADS = 8` (`Kern ask ms`: `31.4 → 20.3–22.3 ms`);
  - Точечная per-texture инвалидация `HostTexture::view_gen: AtomicU32` (`resource.rs`: `want_level`, `let_go_idle`, `OnDemand::uploaded`/`card_wrote`, `Resource::drop`; `TARGETS_AT` перезапись по адресу оставлена с редким `bump_texture_view_epoch`) + разделение `buf_stale` / `tex_stale` в `make_listed_into` + прямой возврат `MadeView::buf` без дубля `shadow::find` + амортизация `forget_resource` (1/256) + 1-из-16 сэмплинг таймера `mk_mark`;
  - Устранение 60–152 ms фризов `is_bake`: новые placed-текстуры в `sync_bake` идут через 0.8-мс Copy Engine (`texture::ahead::take`/`send` + `ahead::drain()`), добавлен флаг `BakeSync::needs_gpu_settle`, `VICTORY_BAKE_RECENT_FRAMES` сужен `64 → 12`;
  - Ускорение `tbl_hit` и `roots`: `SAME_ENTRIES` + `TABLE_WORDS` при промахе `known.find_ready`, гейтинг `slot_tabled_at` по `epoch`, перевод `SHARED_TABLES` с `Mutex` на `RwLock` с атомарными `users`/`parked`, 256-слотовый TLS CPU-кэш `raw_view_cached` для `raw_at`/`raw_uav_at` + батчевый `retire_resource_batched` (`keep_ref_batched`).

---

## 4. Сводка эволюции метрик по проверенным логам

| Этап / Пакет | Сцена / режим | FPS (геймплей) | GPU (`cardmeter`) | Ключевой CPU-показатель | Визуал / стабильность |
|---|---|---:|---:|---|---|
| База (до A) | Full RT | 2.4–9.3 | >80 ms | VRAM ~30 ГБ, фризы | Артефакты, пересветы |
| Пакеты A–C | Full RT, открытый мир | 8.0–10.2 | ~65–80 ms | `preparing` ~80+ ms | VRAM в норме, ~3× рост |
| Пакеты G–J | No RT / `foxhound`-порты | 16.9–26.4 | ~30–40 ms | `victory-submit` `58 → 37 ms` | Чистая картинка |
| Пакеты K–O | Город 4.6k–9.1k draws | 24.3–30.7 | ~32–37 ms | `victory-submit` `26–32 ms` | Чистая картинка |
| Пакеты R–Z | Wave32 + `GUARDS` + `ASK_SPREAD` | 25.6–30.1 (пик 35) | 28.3–31.4 ms | `GUARDS wait = 0.0 ms`, `submit` `21–28 ms` | Чистая картинка |
| Пакеты AA–AE | Enhanced Narrow Barriers + `SKIP_CONST_GI` | 31.9–33.4 (пик 35.8) | **22.4–25.5 ms** | GPU уже тянет **40–44 FPS** | 0 крашей за 5 мин |
| Пакет AL | Тяжёлый город 9k–11.5k draws | **28.0 мед.** (мин 23.9, лёгк. 35.3) | 23.9–26.6 ms | `pipe` спайки `103 → 0`, `tbl_dyn 0.7`, `tbl_flush 5.4` | Картинка 100% чистая |
| Пакет AM | Плотный город + тяжёлый RT/compute | 21.9 мед. (до 30.3) | 34.7–43.6 ms (96% busy) | Выявлены регрессии: `asking 31.4`, `mk_lmiss 77.6`, `is_bake 152` | 0 `WARN`/`ERROR` |
| **Пакет AN** *(короткий 15 с лог)* | **10 888 draws**, натив 1440p (DLSS OFF) | **26.3 fps** (`38.1 ms`) | **28.3–29.4 ms** | `asking 20–22`, `roots 18.5`, `tbl_hit 37.1`, `tbl_make 122.8` | 0 `WARN`/`ERROR`, **355/355** D3D12 Debug |

---

## 5. Реестр отклонённых подходов (НЕ повторять)

1. **`MAX_VIEW_BUCKETS=8`, `SPREAD_CHUNK=32 MiB / 16 MiB`, `VICTORY_UNDER_THREADS=12`:** на Windows 10 усиливают конкуренцию за ядерные блокировки памяти (`MmAddressCreationLock`/VAD) и увеличивают `Kern ask ms` на **+48%** (`20.5–21.8 → 31.4 ms`). Держать `4 / 64 MiB / 8`.
2. **Глобальный `bump_texture_view_epoch()` в `want_level()`, `levels_changed()`, `texture_views_remade()` и на каждый `forget_resource()`:** срабатывает ~41 раз/сек (~2× за кадр), вычищая `ListViews::made` на всех 16 потоках и раздувая `mk_lmiss` до `77.6 ms`. Использовать только точечный `HostTexture::view_gen` и амортизированный `forget_resource`.
3. **Синхронная заливка `sync_bake` через графическую очередь (`ahead = None` + `execute_sync_internal` / `settle_for_fence`) и широкое окно `VICTORY_BAKE_RECENT_FRAMES=64`:** даёт фризы `60–152 ms` при езде по городу из-за ожидания 40-мс графической очереди.
4. **Правка `crates/victory-shader` без крайней необходимости:** ломает хэш и инвалидирует тёплый кэш из 25 789 шейдеров.
5. **`victory-card-sync` (Slice P2), фоновый поток `victory-heap-tex`, `VICTORY_SUBMIT_FRAMES=2` (на NVIDIA с лимитом хипа 1M слотов), `VICTORY_SEND_CHANGED=1`, `Lazy Compare = 64 MB` по умолчанию:** давали регрессии, нестабильность или визуальные артефакты.
6. **Неограниченный `copy.grown` async-upload без partial-mip guard и исчерпание динамических слотов:** вызывали чёрные/прозрачные детали (двери машины Джейсона).

---

## 6. Главные оставшиеся узкие места (по логу Пакета AN)

1. **`VICTORY_THIN max list = 32.3–36.5 ms` на ОДНОМ списке (~9 500 вызовов, в основном `ind = 158–178 ms` суммарно):**
   - Даже при 16 свободных потоках один тяжёлый список на `35 ms` физически не даёт кадру быть быстрее ~28 FPS.
2. **`tbl_make = 122.8 ms` суммарно (из них `mk_lmiss = 71.1 ms`, `mk_lhit = 34.8 ms`, `mk_cbv = 14.9 ms`, `mk_read = 6.5 ms`):**
   - Почему `mk_lmiss` всё ещё `71.1 ms`? Каждый из 16 потоков `victory-list` держит **отдельный TLS `ListViews`**, поэтому один и тот же дескриптор сцены пересоздаётся до 16 раз разными потоками (`view_at` + `shadow::find` + `CreateShaderResourceView`), плюс при достижении 75% заполнения (`49 152` слотов) TLS-кэш сбрасывается целиком.
   - В `mk_lhit` (`34.8 ms`) каждый слот-хит всё ещё берёт per-slot `Mutex` (`self.kept[index]`) в `replace_kept_ref`, хотя на динамических слотах одного эксклюзивного `fresh_tables`-диапазона доступ уже не конфликтует между потоками!
3. **`tbl_hit = 37.1 ms`:** повторный обход записей таблицы на списках с тысячами draw-вызовов.
4. **`roots = 18.5 ms`:** уже сжалось вдвое в AN, но `raw_at` / `raw_uav_at` всё ещё вызывают `CopyDescriptorsSimple` по 1 дескриптору + берут `Mutex` на `self.kept[index]`.
5. **`rst + cls = 17–19 ms`, `pipe = 9.5 ms`, `clamp = 7.8 ms`:** резерв в `HostList::reset`/`close`, поиске пайплайна и клампе `indirect::batch`.
6. **`victory-submit` (`copies 11.6 ms`, `copying back 6.6 ms`, `asking 20–22 ms`):** второй эшелон после `VICTORY_THIN`.
7. **GPU (`cardmeter = 22.4–29.4 ms`, до `35–43 ms` в отдельных RT-зонах):** на видеокарте уровня RTX 5090 в стандартном городе уже 34–44 FPS; в тяжёлых точках `compute 3b471c122be79b3e` (`8.55 ms` в 10 бакетах) остаётся главным GPU-потребителем.

---

## 7. План большого пакета обновлений (подготовка к тесту на другой машине)

Так как тестировать на живой игре сейчас можно реже, следующий мега-пакет (условно **Пакеты AO + AP + AQ**) целесообразно собирать из независимых, **100% покрытых D3D12 Debug Layer / unit-тестами** улучшений с env-переключателями (на случай быстрого A/B или точечного отката на новой машине):

1. **Пробой `mk_lmiss` (`71.1 ms`) — общий lock-free/sharded пул скомпилированных CPU-дескрипторов + устранение сбросов по 75%:**
   - Вынести кэш уже созданных CPU-дескрипторов текстур/буферов из 16 разрозненных TLS-куч в **шардированный (64 шарда) потокобезопасный CPU-пул** (или 2-уровневый L1 TLS + L2 shared CPU heap), чтобы один дескриптор создавался драйвером **1 раз вместо 16 раз**.
   - Заменить грубый полный сброс `views.made` при 75% заполнения на кольцевой/LRU-сброс старых поколений.
2. **Пробой `mk_lhit` (`34.8 ms`) и `roots` (`18.5 ms`) — убрать per-slot `Mutex` на `HostHeap::kept` для динамических слотов:**
   - Динамические слоты (`index >= count`) выделяются эксклюзивно одному командному списку (или разделяются как read-only в `SharedTables` после завершения записи). Замена `Mutex<Option<ID3D12Resource>>` на lock-free fast-path / per-list владение ссылками уберёт десятки тысяч `Mutex::lock/unlock` на кадр и в `make_listed_into`, и в `constant_at_into`, и в `raw_at`/`raw_uav_at`.
3. **Пробой `tbl_hit` (`37.1 ms`) и `max list = 35 ms` (`ind = 158–178 ms`):**
   - Кэшировать разобранный список non-CBV записей для `(table, n, hash)` (чтобы при промахе `find_ready` между разными `plan` не перечитывать и не проверять повторно одинаковые SRV-слоты).
   - Ускорить `indirect` / `indirect::batch` (`clamp = 7.8 ms` + цикл `ind = 158–178 ms`): профилировать и сократить per-draw оверхед внутри `execute_indirect` и `bind`.
   - Параллельная трансляция сверхдлинных списков (`> 3 000` вызовов) — исследовать безопасное расщепление `thin::replay` на 2 host-листа или снижение стоимости на 1 вызов, чтобы сбить `max list` с `35 ms` ниже `20 ms`.
4. **Пробой `mk_cbv` (`14.9 ms`) и `roots` (`18.5 ms`):**
   - Батчить `raw_at`/`raw_uav_at` и коалесировать `CopyDescriptors` по всему draw-вызову.
   - Убрать лишний `GetGPUVirtualAddress()` в `raw_view_cached` (передавать `s.base_gpu()`, который уже закэширован в `Shadow` без COM-вызова!).
5. **Ускорение `rst + cls` (`17–19 ms`) и `pipe` (`9.5 ms`):**
   - Локальный кэш `title_pso -> Arc<HostPipeline>` в `draw::State` (минус глобальный RwLock/HashMap lookup на каждом `SetPipelineState`).
   - Оптимизация `HostList::reset` (`states`/`twins`/`deferred` clear без лишних аллокаций и блокировок).
6. **Оптимизация `victory-submit` (`copies 11.6 ms`, `copying back 6.6 ms`, `asking 20–22 ms`):**
   - Уменьшение избыточных проверок `GetWriteWatch` для редко меняющихся диапазонов и ускорение слияния в `land.rs` / `shadow.rs`.
7. **Автоадаптация под железо другой машины в `VIctory-Launcher.exe`:**
   - Корректный автодетект GPU/VRAM/CPU (чтобы на машине с меньшим числом потоков или меньшей VRAM автоматически подбирались безопасные `VICTORY_UNDER_THREADS`, `card_windows_mb`, `dlss_mode`).

---

## 8. Чек-лист переноса на другую машину

1. **Код / бинарники:** клонировать/перенести ветку `windows10` (`HEAD = 04cf5c8`) или папку `out/VIctory-FullRT/` целиком (вместе с `D3D12\D3D12Core.dll`, `D3D12SDKLayers.dll`, `bin\x64\` Streamline/DLSS).
2. **Кэш шейдеров (очень важно!):** перенести папку `C:\Users\Aleks\AppData\Local\VIctory\cache-pareto` (25 789 скомпилированных шейдеров — сохранит время прогрева; если на другой машине другая архитектура GPU, драйверный кэш NVIDIA/AMD пересоберётся сам при первом входе, но DXIL-кэш `victory` останется валидным!).
3. **Настройка `out/VIctory-FullRT/victory-launcher.toml`:**
   - Обновить `game_dir`, `streamline_dir`, `cache_dir` под пути новой машины;
   - Вернуть `dlss_mode = "quality"` (или `"off"` / нужный апскейлер, если на другой машине не NVIDIA RTX);
   - Оставить `extra_env = "VICTORY_RT_SKIP_CONST_GI=1; VICTORY_NARROW_UAV_BUF=all"` и `profile_log = true` для замера.
4. **Проверка целостности после переноса:** убедиться, что `D3D12\D3D12Core.dll` лежит рядом с `victory-3d-rtx-pareto-residency.exe` (Agility SDK 620 обязателен на Windows 10).

---

## 9. Мегапакет обновлений (Волны 1–4 + Волна 5A `victory-shader`) — собрано и развёрнуто

Все ключевые фиксы и оптимизации из соседних веток `foxhound` (`0411208`), `victory-nvidia-repo` (`5634cc7`) и `orig_update` (`c5b63be`) перенесены на ветку `windows10` поверх пакета AN (`04cf5c8`) без потери ни одной Win10-оптимизации и без внешнего `victory-profile` (все встроенные таблицы и патчи сохранены).

### Что вошло
- **Волна 1 (Стабильность, багфиксы, Win10/Win11-портабельность):**
  - Динамический Agility SDK (`apps/victory/src/agility.rs`, `/DELAYLOAD:d3d12.dll`, `D3D12SDKVersion=620` в `.data`), корректно работает и на Win10 (с `D3D12\D3D12Core.dll`), и на Win11.
  - AOT-предкомпиляция всех 47 внутренних HLSL-шейдеров в `crates/victory-gpu/build.rs` + `shader_sources.rs` + `shaders.rs`.
  - Критические фиксы: `shadow.rs` `.take(64)` -> точный `Buffers::max_size()`, фикс утечек `BY_ADDRESS_CARD` и `Shadow::fallback`, фикс NVIDIA `dynamic_slots_for` (393 216 слотов), `Through::fits`, `pool::in_block`, `host::read_there` (чтение committed-памяти в промежутках между view), `Spans::note <4 KiB`, `VICTORY_HAIR=0` (`pipeline.rs`), `VICTORY_XMEM_OWN_SEARCH` (убирает 27s deadlock), `xasync`/`lifecycle` Condvar UAF, `dsp` atomic race, `dstorage` `FILE_SHARE_READ|WRITE|DELETE`, `publish_staging` rename-race, `queue::SuspendX`/`ResumeX`, `ClearState` (slot 11).
  - Умная адаптация под **RTX 4080 Super (16 GB) + Ryzen 7 7800X3D (8C/16T) + 64 GB DDR5**: авто-масштабирование потоков в `victory-launcher` (`UNDER=4, LAND=4, THIN=8` для 16T vs `8/8/8` для 32T), `VICTORY_RESIDENCY_PRIORITY_MIN_GB=24` (автоотключение priority-thrashing на 16 GB VRAM), `vram_keep` с 2/1/3 GiB headroom, `VICTORY_SMALL_WHEN_FULL=1`, `VICTORY_ALLOCATOR_TRIM=1`, `VICTORY_SPARE_WARM_MB=128`, `VICTORY_AHEAD_PRESSURE=1`.
- **Волна 2 (CPU, GPU, I/O, VRAM-оптимизации):**
  - `victory-formats`: BC2 + 15-lane rANS + `foxhound` AVX2 SIMD `fast_rounds_avx2` + TLS `Scratch` + BC7 history-wrap fix (1,076/1,076 goldens); `texture.rs` `XorAxes` LUT + `DetileParams` + `detile_rect`.
  - `victory-gpu`: lock-free `kept_raw` fast-path + `raw_at_gpu`/`raw_uav_at_gpu` (без `GetGPUVirtualAddress`/`GetDesc`), локальный MRU-кэш `HostPipeline` + `bound_psos` в `draw::State`, `find_root_cbv` (минус копии констант), `VICTORY_UNIFIED_BACK`, `VICTORY_RANGE_MEMO`, `MERGE_STRIPES=64`, `VICTORY_PLACED_WAIT=narrow`, `scoped_uav_barriers`, `VICTORY_LAND_CAPTURE=1` (opt-in), zero-clone `card_take`, `send::PlanBuffers` + `SEND_KEEP_SECONDS=10` + bg drop, `VICTORY_REFUSED_KEEP`, `VICTORY_ALIAS_VIEW=1` (`ID3D12Device10`), `VICTORY_SLOT_EVICT_ASIDE`, `VICTORY_TEXTURE_TURN_MAX=64`, `texture/ahead.rs` contention pacing, `BarScratch` TLS в narrow barriers, `VICTORY_SMALL_COPY=1024` SSE2, `VICTORY_MESH_ONE_DIM=1`, `VICTORY_NEUTRAL_ALPHA=0x7F` + `NEUTRAL_ALL_KINDS`, `pipeline/journal.rs` crash blacklist + stamped shader cache (`t-a42ba4728dacddc4`, команда `victory caches [--delete]`).
  - `victory-hle`: `xboxbvh.rs` (`VICTORY_BVH_STUB=1`), Raw Input `VICTORY_RAW_KEYS` + DualSense/DS4 raw HID (`gameinput/hid.rs`), `VICTORY_XMA_PRIORITY=2`, `VICTORY_REPORT_CORES`, `VICTORY_TITLE_SLOW_SPREAD=1`, `VICTORY_KEEP_AWAKE`, `dpi_aware()`, `reserve_title_spare()`.
- **Волна 3 (Апскейлеры, форматы экрана, лаунчер):**
  - AMD FSR 3.1/4 PC upscaler (`VICTORY_FSR_UPSCALE`) + AMD FSR 3/4 Frame Generation (`VICTORY_FSR_FRAMEGEN`) + `stretch` fallback + DLSS `standard_size` / `DLSS_SHED` / `FRAMEGEN_RESERVE_MB` / MFG `2x..6x` / `FRAMEGEN_SNAPSHOT`.
  - Разрешения `1440p`, `3440x1440` ultrawide, `1920x1200` (16:10), `VICTORY_FIT_BARS` в `compose.rs`.
  - Обновлённый `victory-launcher.exe` (все новые флаги, пресеты и авто-масштабирование потоков, полная обратная совместимость с `victory-launcher.toml`).
- **Волна 4 (Opt-in модули, по умолчанию OFF):** `VICTORY_PRESENT_ASIDE=1`, `VICTORY_GPU_DETILE=1`, `VICTORY_POOLED_BUFFERS=1`, `VICTORY_WINDOWS_TILED=1`, `VICTORY_VIEW_REPOINT=1`, `VICTORY_QUERIES=1`, `VICTORY_TEXTURE_PARTIAL=1`, `VICTORY_TABLE_DEDUPE=1`, `VICTORY_LAZY_TWINS=1`.
- **Волна 5A (`victory-shader`, без Wave 5B HWRT/rayquery):**
  - `SLOT_CODE_TABLE=249` (`t249`, `VICTORY_CODE_TABLE_PRIVATE=1`), `SLOT_WAVE_SCRATCH=249` (`u249`), `USER_GROUPS_X=0x109`, `USER_GROUPS_Y=0x10a` (без коллизий со слотами `windows10` `250/251/0x108`).
  - `set_host_nvidia(bool)` -> `HOST_FLOAT_ALL` по умолчанию ON на NVIDIA; `UNFOLDED_BY_DEFAULT = &["lightAtlas"]`; `opt.rs` guarded-demand `FOLD` + CFG pruning + trampoline threading; `VICTORY_INT_NATIVE`, `VICTORY_ATOMIC_SUB_LOOP`, `VICTORY_LDS_LOCKSTEP` + `VICTORY_WAVE_RETIRE=1`, фикс white-dot stipple в `intersect.rs`, `lower/cube_array.rs`, `lower/buffer_store.rs`, `lower/trips.rs`, `UavOrder`, GF(2) XOR-DAG в `resource.rs`, все 4 PR #479 wave64/32 фикса, `mip_lod_bias_for_host()`.

### Проверки и развёрнутые бинарники (`out/VIctory-FullRT/`)
- **`cargo clippy --workspace --tests -- -D warnings`** и **`--all-features`**: **0 ошибок, 0 предупреждений**.
- **Тесты:**
  - `victory` (26/26), `victory-formats` (69/69, включая 1 076/1 076 BC1–BC7 goldens), `victory-hle` (224/224), `victory-launcher` (7/7), `victory-loader` (78/78), `victory-pipeline` (15/15) — итого **419 / 419 passed**.
  - `victory-gpu` (NVIDIA heap mode): **718 / 718 passed, 0 failed** (38 ignored).
  - `victory-shader --all-features`: **484 passed, 0 логических ошибок** (62 аппаратных SM 6.6 теста ожидаемо пропущены/недоступны без дискретной GPU на сборочном ПК).
- **SHA256 развёрнутых бинарников (идентичны `target/`):**
  - `victory-3d-rtx-pareto-residency.exe` (`15 250 432` B, Subsys=3, Agility=True): `EE4539890ACC2012BCCD5E4A9CB5794F0ED0A377A7F0D3C6264B6D5A09225543`
  - `victory-diag.exe` (`18 810 368` B, Subsys=3, Agility=True): `999C1AF58004BCC786984D79994323143C38BECFB78B92BD7501C37CC8513501`
  - `victory-launcher.exe` (`863 744` B, Subsys=2, ComCtl32v6=True, 3-вкладочный GUI со всеми настройками Волн 1–5A + очисткой кэша): `4204A7252E71BFC6AB001E0B06AC732F008035F80BDF5C1686335FCF1F59547B`
- **Штамп нового шейдерного кэша (Волна 5A):** `t-a42ba4728dacddc4` — при первом запуске на RTX 4080 Super произойдёт одноразовый холодный прогрев шейдеров в отдельную папку `shaders/t-a42ba4728dacddc4` (старые папки не мешают, их можно потом очистить командой `victory-3d-rtx-pareto-residency.exe caches --delete`).
