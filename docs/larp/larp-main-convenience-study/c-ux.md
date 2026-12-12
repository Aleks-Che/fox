# C — UX-удобства larp-main против наших: сравнительное изучение и вердикты

Статус: анализ (read-only), ветка `windows10`. Исходники не менялись.
Источники: `larp-main/` (read-only), наши `apps/victory-launcher`, `apps/victory`, `crates/victory-*`.
Предыстория: `docs/larp-main-audit-report.md` §4 (строки 648–650, 666) отсеял весь UX-блок как «не perf».
Пользователь теперь хочет удобства — этот документ переоценивает целесообразность каждой фичи.

Ключевые факты, установленные при изучении:

- **Оба проекта целят в один и тот же исполняемый файл**: BLAKE3 `b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93`
  (`game_scarlett_master.exe` 1.0.2.1). У larp это единственная запись в `HOOKS`
  (`larp-main/crates/larp-game/src/hooks.rs:1384`), у нас тот же хэш в `apps/victory/src/native_1440p.rs:25`
  и в комментариях `crates/victory-loader/src/frame_rate.rs:5`. Знание offset'ов larp переносимо на наш билд 1:1.
- **Наш лаунчер** (`apps/victory-launcher`, ~205 KB: `config.rs` 108 KB, `ui.rs` 88 KB, `runner.rs` 14 KB) —
  нативный Win32 GUI, **6 вкладок** (Графика/апскейлеры, Оптимизации, Волна 4 и логи, Диагностика LARP,
  VRAM и кэш LARP, Производительность LARP), TOML-настройки. Применяет всё **до запуска** через
  `cfg.build_env()` → переменные `VICTORY_*` (`runner.rs:21-30, 51-84`). Live-канала нет (IPC/pipe не найдены).
- **У нас уже есть зачатки live-применения**: `ask_texture_detail()` — атомик, читаемый при каждом запросе
  mip-уровня (`crates/victory-gpu/src/resource.rs:1587-1619`), с комментарием «Live: the launcher's slider,
  track T-H, will call it». Но канала вызова из лаунчера нет.
- **У нас уже есть минимальный mod-loader**: `load_mods()` (`apps/victory/src/main.rs:396-431`) — грузит все
  `.dll` из `%LOCALAPPDATA%\victory\mods` перед запуском тайтла, без ASI, без winmm-прокси, без подмены имени.
  Флага отключения нет (opt-in фактом существования папки).
- Лицензии совместимы: оба репозитория GPL-3.0 (порты из Darner — GPL-3.0-or-later).

---

## 1. Таблица вердиктов

| # | Фича larp | Вердикт | Объём larp (код) | Ценность для нас |
|---|-----------|---------|------------------|------------------|
| 1 | **zip-logs** (`apps/larp/src/ziplogs.rs`) | **БРАТЬ** (адаптация) | 42 KB (ядро ~25 KB, остальное тесты) | Высокая: упаковка логов+конфига для баг-репортов, sanitize путей пользователя. Зависимостей нет (Store-zip вручную). |
| 2 | **advisor** (`apps/larp/src/advisor.rs`) | **БРАТЬ** | 6.4 KB (ядро ~4 KB) | Высокая при малой цене: детект XMP/EXPO-off (RAM ниже rated) + предупреждение о shader heap <1 GiB. Read-only, без админа, суб-миллисекунды. |
| 3 | **Live-применение layer-side настроек** (механизм `ask()` + `ours()`, `settings.rs:338-370`) | **БРАТЬ ИДЕЮ** (свой канал launcher→runtime) | механизм ~5 KB; сами GPU-фичи у нас частично есть | Ключевая ценность F10 без F10: texture detail уже live-ready (`resource.rs:1596`), остальные — по мере появления. |
| 4 | **F10-меню целиком** (`settings.rs` + `settings/{menu,look,share,extra,file}.rs`) | **НЕ-БРАТЬ** | 270 KB + реестр `larp-game/settings.rs` 38 KB | Дублирует наш лаунчер; Controls-вкладка тянет отсёянный ~700 KB input-блок; input-swallow/GDI/i18n — огромная поверхность сопровождения. |
| 5 | **Overlay-рендер** (`larp-gpu/overlay.rs` + `overlay/*`) | **ОТЛОЖИТЬ** (только мини perf-панель F9) | 112 KB (из них perf 25 KB + font 18 KB + painted 15 KB) | Полный не нужен; малая панель FPS/1% low/VRAM полезна для диагностики без alt-tab. |
| 6 | **Settings-manager hook** (live-поля тайтла: `applying`/`asking`, `settings.rs:1043-1180`) | **ОТЛОЖИТЬ** | ~30 KB + detour-движок 38 KB (`larp-loader/{detour,callhook}.rs`, iced-x86) | Единственный путь к live-переключению gamma/FPS-cap/quality-полей тайтла. Offset'ы известны для нашего билда, но у нас нет runtime-detour инфраструктуры (мы патчим образ статически). |
| 7 | **Локализация** (`larp-core/i18n.rs` + `build.rs` + `locales/*.json`, 11 языков) | **ОТЛОЖИТЬ** (en — по запросу) | 21 KB код + 425 KB JSON | Наш лаунчер русский, консоль runtime — английский. 11 языков не нужны; механизм (compile-time каталоги + атомик) чистый, но контент — основная цена. |
| 8 | **prompts** (PS-иконки/кейкапы вместо Xbox-картинок, `larp-game/prompts*`) | **НЕ-БРАТЬ** | 135 KB | Косметика контента тайтла; хук UI-streaming + GFX-формат, build-зависимо; у нас DualSense raw HID уже есть, иконки не меняем. |
| 9 | **Моды: ASI/winmm-proxy/LARP_HOST_NAME/MFG Unlocker** (`mods.rs`, `host_name.rs`) | **НЕ-БРАТЬ** (наш минимальный DLL-loader оставить) | 33 KB + 11 KB + MFG-блок | ASI-хосты (ViceHook), delay-load winmm, PEB-подмена имени — безопасность/AV/DMCA-риски, вне нашей цели. Наш `load_mods()` уже покрывает «чистый» сценарий. Добавить только `VICTORY_NO_MODS`. |
| 10 | **Трейнер-страница Z-ROX** (`LARP_TRAINER`, `gameinput.rs:1921-1992`) | **НЕ-БРАТЬ** | ~3.5 KB | Это не трейнер, а input-hold совместимость со сторонним чит-меню. Вне scope (читерство, онлайн-баны), фиксированный адрес страницы может конфликтовать. |
| 11 | **Экспорт/импорт настроек одним ini** (`settings/share.rs`) | **ОТЛОЖИТЬ / уже есть эквивалент** | 44 KB (часть п.4) | У нас TOML-конфиг лаунчера — его и копируют/шерят. Отдельный формат не нужен; sanitize-идея полезна для zip-logs. |

Суммарно «UX-блок» larp ≈ **537 KB кода + 425 KB локалей** (аудит оценил ~400 KB — это только settings+overlay;
prompts и i18n сверху). Браать целиком нецелесообразно; целесообразное ядро — **~10 KB портируемого кода
(zip-logs ядро + advisor) + свой live-канал ~5–15 KB**.

---

## 2. F10/overlay отдельно: механизм и ключевой вопрос live-настроек

### 2.1 Как устроено (не ImGui, не внешний Present-хук)

Слой сам владеет swap chain (HLE), поэтому overlay рисуется **на хосте, поверх готового кадра**:

- **Рендер — CPU, без GPU-текста и без ImGui**: панель рисуется в пиксели на процессоре **только при смене
  содержимого**, кладётся в свой upload buffer, и каждый present копирует её в back buffer
  (`CopyTextureRegion`) — `larp-main/crates/larp-gpu/src/overlay.rs:1-15`. Когда ничего не показано, present
  читает один атомик; на recording-потоках не выполняется ничего.
  - «Классический» вид: собственный битмап-шрифт 5×9 (Scale2x до 10×18), сетка 76 колонок, 14 видимых строк
    (`overlay/font.rs:1-8`, `settings/menu.rs:87-96`).
  - «Новый вид» (стиль Darner F1): **GDI** (Bahnschrift/Verdana), референс 1920×1080, масштаб в 16:9 область,
    фон 20% прозрачности, альфа-блендинг по пикселю (`settings/look.rs:1-13`). Клавиша M переключает вид;
    если GDI не смог — fallback на классику.
- **Ввод**: меню получает долю каждого опроса ввода тайтла (`larp-hle/src/modules/gameinput.rs:536-544`
  `menu_input` → `settings::menu::input_with_state`). Открытие: F10, либо View+Menu / LB+RB+View на паде
  (`gameinput.rs:511-519`). Пока меню открыто (и до отпускания зажатых клавиш после закрытия) тайтлу не
  передаётся ни пад, ни клавиатура; `Swallow` с границей `SWALLOW_MAX = 2 s` защищает от залипания (#1254,
  `menu.rs:45-85`). Навигация: стрелки/Enter/Escape/Tab/PageUp/PageDown, d-pad/стик/A/B/shoulders,
  rebind клавиш, сброс строки (X/Space) и всей вкладки (Y/F).
- **Применение значений — через собственный менеджер настроек тайтла** (`larp-hle/src/settings.rs`):
  - `applying(block)` (:1043) — на входе `frame_settings_mgr_apply(manager, block, flag)`: в блок 0x6F8 байт,
    который тайтл вот-вот сделает текущим, вписываются наши значения (boot-apply получает их до всех чтений).
  - `asking(manager)` (:1128) — на входе `frame_settings_mgr_needs_update(manager)` (условие узла job-graph,
    спрашивается каждый кадр): если есть queued-изменение и менеджер не занят pending/restart-pending,
    копия текущего блока с новым значением отдаётся в `set` через vtable-слот. Дальше — путь самих меню тайтла:
    pending → commit на update; restart-list → restart-pending + **frame reset** на границе кадра
    (render thread пересоздаёт targets/pools/passes, 48 колбэков).
  - Хуки: `SettingsManager` (`larp-game/src/hooks.rs:670-702, 1811-1826`): apply RVA `0x1D7_0C40`,
    update `0xCA_B420`, needs_update `0x4F_6C90`, current block `+0x848`, pending flag `+0x2488`,
    restart flag `+0x248B`, set-слот vtable `0x40`. Каждый хук сверяет первые байты инструкции (entry-сигнатура)
    перед записью detour.
- **Реестр опций**: `larp-main/crates/larp-game/src/settings.rs` — 103 опции (`SETTINGS`, :249-641):
  22 «Picture» (эффект прочитан в коде тайтла) + 81 «Untested» (поля, которые тайтл читает, но эффект на хосте
  не проверен). У каждой: offset в блоке, тип, choices, `When`, env-переменная-победитель.
- **Build-зависимость**: вся таблица хуков — под один билд (BLAKE3 выше). Без хука needs_update
  (`Opt::when(live=false)`, `settings.rs:86-88`) **все** блочные Now/Reset деградируют до `When::Start`;
  upscaler Reset требует `dlss::live()` (хук frame reset), HUD placement/scale при virtual_hud — Reset/Start
  (`settings.rs:77-91`). Layer-side опции от хуков тайтла **не зависят**.

### 2.2 Ключевой вопрос: какие LIVE-настройки даёт F10, которых нет у нашего лаунчера

Наш лаунчер применяет всё до запуска (env + статические патчи образа). F10 меняет значения **в работающем
процессе**. Список (по `SETTINGS` и `ours()` `settings.rs:338-370`):

**A. Layer-side (хуки тайтла не нужны; атомик-запросы, потребляемые render-потоком):**

| Опция | When | Механизм larp | Наш статус |
|---|---|---|---|
| `texture_detail` (0–2 уровня грубее) | Now | `cardmem::ask_texture_drop` | **Уже live-ready**: `ask_texture_detail` (`resource.rs:1596`), env сеет один раз; нет канала вызова |
| `frame_generation` (off, 2x–6x) | Now | `dlssfg::ask` | `VICTORY_FRAMEGEN_FRAMES` читается один раз (`streamline.rs:452`); live требует реинита FG |
| `frame_generator` (dlss/fsr/mvfg/ditto) | Now | `dlssfg::ask_generator` | Выбор бэкенда у нас до запуска (`VICTORY_DLSS`/`VICTORY_FSR_FRAMEGEN`) |
| `reflex` (off/on/boost) | Now | `reflex::set` — NVAPI `D3D_SetSleepMode` или Streamline (`reflex.rs`, 23 KB) | Reflex только внутренний для FG (`streamline.rs:330 REFLEX_ON`); пользовательского тумблера нет |
| `upscaler_sharpening` (0–1) | Now | `sharpen::ask` (свой NIS/FSR-шарпен-пасс, 23 KB) | Нет отдельного пассa; шарпенинг FSR — флаг в dispatch (`fidelityfx.rs:88`) |
| `exposure` (−2…+2 EV) | Now | `planes::ask_exposure` (EV-офсет в compose-плоскости) | Нет |
| `hud_placement` / `hud_scale` | Now* | `hud_layout::ask_*` (*при virtual_hud — Reset/Start) | Нет (наш `VICTORY_FIT_BARS` — статика до запуска) |
| `language` | Now | `i18n::set_language` (атомик-индекс каталога) | Нет (лаунчер ru захардкожен, runtime en) |
| `first_person` (F7) | Now | `firstperson::set` + хук селектора камеры (`hooks.rs:2100-2140`) | Нет; build-зависимый хук, «Game build 1.0.2.1 only» |
| `upscaler` / `upscaler_mode` | **Reset** | `dlss::ask_upscaler/ask_scale` + frame reset тайтла | Статический патч `native_1440p::prepare_upscaler` до запуска |

**B. Поля блока настроек тайтла (нужен settings-manager hook):**

| Опция (offset в блоке 0x6F8) | When | Наш статус |
|---|---|---|
| `frame_rate` 30/40/60 (`0x660`) | Now | Статический патч двух сайтов чтения (`victory-loader/frame_rate.rs`, `VICTORY_TITLE_FPS`/`VICTORY_FRAME_INTERVAL_MS`) — до запуска |
| `gamma` 0–30 (`0x490`) | Now | Нет |
| `motion_blur_limit` (`0x570`), `motion_blur_scale` (`0x574`) | Now | Нет |
| `motion_blur` (`0x56C`), `taa` (`0x4CC`), `scaling_mode` (`0x594`), `sync_interval` (`0x664`) | **Reset** (live через frame reset, без рестарта процесса) | Нет |
| ~68 полей вкладки Untested: `lighting_quality`, `particle_quality`, `tessellation`, `water_quality`, `async_compute_enabled`, `bvh_quality`, все `texture_distance_*`, `grass_lod`, `object_detail_distance`, `rt_*` тени, `vrs_enabled`, `texture_level_bias`, … | Now | Нет; **у larp они сами помечены «эффект не проверен»** |
| ~13 полей Untested (`directional_shadow_quality`, `global_illumination_quality`, `mirror_quality`, `reflection_quality`, `subsurface_scatter`, `soft_shadows`, `deepsurface`, `water_simulation`, …) | Reset | Нет |

**C. When::Start (преимущества перед нашим лаунчером нет):** `resolution` (`0x654/0x658` — окно/back buffers
создаются один раз), `nvapi_cvv` (выбор upload-буферов при старте устройства). Наш лаунчер делает то же самое.

**Вывод по ключевому вопросу.** Уникальная ценность F10 — две вещи:
1. **Live-переключение layer-side опций** (группа A) — без рестарта, атомиками. Для этого **не нужен ни overlay,
   ни хуки тайтла**: достаточно канала «лаунчер → runtime» и существующих/новых `ask_*`.
2. **Live-переключение полей тайтла** (группа B) — через собственный менеджер тайтла, включая «Reset»-поля
   (это frame reset, а не рестарт процесса). Для этого нужен runtime-detour + хук менеджера; offset'ы известны
   для нашего билда, но инфраструктуры detour у нас нет (мы патчим образ статически до запуска).

### 2.3 Стоит ли переносить in-game overlay ради live, или дешевле live-применение в лаунчере

**Дешевле — live-применение в лаунчере (вариант A).** Сравнение:

| Вариант | Что даёт | Цена | Риски |
|---|---|---|---|
| **A. Live-канал launcher→runtime** (рекомендуется) | Группа A по мере готовности: texture detail сразу (атомик уже есть), далее FG/exposure/sharpen по мере реализации GPU-фич | ~5–15 KB: именованный канал/файл + фоновый polling-поток в runtime + контролы в существующих вкладках. Без рендера, без хуков тайтла, без i18n | Гонки применения (атомик безопасен); персистентность (запись обратно в TOML); лаунчер должен оставаться открытым (alt-tab) |
| **B. Мини-overlay в игре** (F9 perf-панель + 2–3 хоткея) | Диагностика без alt-tab (FPS, 1% low, VRAM/RAM, pipelines); хоткеи для самых ходовых live-опций | ~30–50 KB: порт `overlay/font.rs`+`painted`+`perf` либо свой CPU-paint; интеграция в наш present (в `host.rs`/`compose.rs` уже есть overlay-плоскость) | Новый код в горячем пути present (у larp скрытая панель = 1 атомик — образец); шрифт только ASCII (кириллица для ru-панели потребует расширения глифов) |
| **C. Полный F10** | Всё, включая 81 untested-поле и Controls-вкладку | ~500 KB+ порта: меню+look+share+extra+file, i18n, input-swallow, GDI-вид, settings-manager hook + detour-движок 38 KB (+ зависимость iced-x86, у нас её нет), Controls тянет отсёянный ~700 KB mouse-блок | Огромная поверхность сопровождения; баги ввода (#1254-класс); дублирование нашего лаунчера; untested-поля не проверены даже у larp |

Рекомендация: **A сейчас, B отложить, C не брать.** Вариант A уже предвиден в нашем коде
(`resource.rs:1585-1586`: «the launcher's slider, track T-H, will call it») — это естественное продолжение,
а не новый подпроект. Группа B (поля тайтла) — отдельный отложенный трек: имеет смысл только если появится
runtime-detour инфраструктура и подтверждённая потребность в live-качестве картинки; большинство полей —
«untested» даже у larp, переносить их вслепую нельзя.

---

## 3. По каждой целесообразной фиче: механизм, наш эквивалент, дизайн интеграции, объём, риски, флаг

### 3.1 zip-logs — БРАТЬ (адаптация)

**Механизм larp** (`apps/larp/src/ziplogs.rs`, команда `larp zip-logs`, `main.rs:295`):
- Собирает: `logs/*.log` и `bin/logs/*.log` (:553-569), `options.ini`, `controls.ini` (поиск в нескольких
  местах, :521-537), `data/<titleid>/crashes.log` и `settings.ini` (:590-608).
- **Sanitize**: маскирует имя пользователя в абсолютных путях `Users/<name>` и `home/<name>` → `<user>`
  (`sanitize_text`, :14-56, с тестами на mixed separators, JSON-escaped, Unicode, «: access denied»-хвосты),
  плюс точный путь собственного профиля (`redact_profile`, :152). Не трогает относительные asset-пути и URL.
- **Zip вручную, метод Store (без сжатия), без внешних зависимостей** (:312, :409-488): свой CRC32 (:300),
  local/central headers, проверка лимитов u16/u32 с отказом вместо усечения (:365-407). Имя
  `larp-logs-<timestamp>.zip`, уникализация (:490), вывод списка содержимого и размера, предупреждение
  «Review the ZIP before sharing» (:630).
- Объём: 42 KB, из них ~17 KB тесты; переносимое ядро ~20–25 KB.

**Наш эквивалент**: отсутствует. Логи у нас есть: `crashes.log` (`apps/victory/src/run.rs:442`,
`victory-loader/src/crash.rs` — unhandled exceptions + паники + последний debug-вывод тайтла),
`last-run-prof-rt.log` (лаунчер при `profile_log`, `runner.rs:86-104`), stderr-tracing
(`victory-core/src/logging.rs` — только stderr, файла нет). Конфиг — TOML лаунчера.

**Дизайн интеграции**: команда `victory.exe zip-logs` + кнопка в лаунчере (вкладка «Волна 4 и логи»).
Состав архива: `crashes.log`, `last-run-prof-rt.log` (и любые `*.log` рядом с victory.exe/лаунчером),
TOML-конфиг лаунчера, `victory.example.toml`-подобный снимок effective env (можно печатать `build_env`
без значений путей — по образцу sanitize), краткая сводка запуска (build hash, GPU/драйвер — уже есть
в census/inspect). Портировать `sanitize_text`/`redact_profile` + Store-zip writer почти дословно
(лицензии совместимы), заменив источники файлов на наши. Тесты redaction/zip-лимитов перенести.

**Объём работ**: ~15–25 KB нового кода (порт ядра + наши источники + кнопка). **Зависимость от билда: нет.**
**Риски**: приватность — redaction best-effort (имена файлов/пути вне профиля могут остаться; предупреждение
при выводе обязательно); Store-zip без сжатия — логи текстовые, размеры малы (десятки KB–MB), приемлемо.
**Флаг**: не нужен (команда). Опционально `VICTORY_ZIP_LOGS_DIR` для места вывода — не обязательно.

### 3.2 advisor — БРАТЬ

**Механизм larp** (`apps/larp/src/advisor.rs`, вызов `advisor::check(heap)` в `run --execute`, `main.rs:280`):
1. **NVIDIA shader heap**: если профильный heap <1024 MiB (или не задан) — предупреждение о риске
   `0x887A0005` Device Lost + строка-фикс (`advisor.nv_heap_warn/fix`, :16-22). Значение приходит из
   `nvprofile::query_heap_mb` (NVAPI-чтение настройки `0x001ABC0F`).
2. **XMP/EXPO-off**: `GetSystemFirmwareTable('RSMB')` → SMBIOS Type 17 (Memory Device): populated DIMM
   (size ≠0/0xFFFF), rated 2400–20000 MT/s, configured ≥1600, `configured+200 < rated` → предупреждение
   «RAM работает на X MT/s вместо rated Y» (:37-109). Берётся худший (самый медленный) DIMM.
   Read-only, без админа, суб-миллисекунды; защита от кривых таблиц (обрезанные/битые — тесты :163-172).
- Флаг `LARP_NO_ADVISOR=1` глушит (:12-14). Объём 6.4 KB (ядро ~4 KB + тесты ~2.5 KB).

**Наш эквивалент**: частично — `victory nv-profile` (Show/Apply/Remove через UAC, `apps/victory/src/nvprofile.rs`
24 KB, кнопки лаунчера `runner.rs:179-239`) умеет **показать/применить** heap, но **не предупреждает автоматически**
при старте. XMP/EXPO-детекта нет вовсе.

**Дизайн интеграции**: порт `parse_smbios_ram_below_rated` + `check_ram_below_rated` (чистые функции,
Windows-only) в `apps/victory` (например, `advisor.rs`) и вызов в `run --execute` перед запуском тайтла;
heap-предупреждение — рядом с существующим nv-profile-чтением. Дублировать в лаунчере: строка-статус на
вкладке «Производительность» (RAM: configured/rated; heap: текущий MiB) — лаунчер уже умеет звать
`victory nv-profile` и парсить вывод; для RAM можно добавить `victory advisor --json`. Тексты — русские
(лаунчер) / английские (консоль runtime), как у нас сейчас.

**Объём работ**: ~4–6 KB порта + ~2–4 KB интеграции. **Зависимость от билда: нет** (SMBIOS/NVAPI — хост).
**Риски**: ложные срабатывания на платах с кривым SMBIOS (rated=0/мусор) — их диапазоны guards уже отсекают;
предупреждение должно быть одноразовым и не блокирующим. Пользовательская ценность реальна: XMP-off —
типичная причина низких 1% low на нашей аудитории (Ryzen + DDR4/DDR5), а heap <1 GiB — известный источник
Device Lost, который наш nv-profile уже лечит.
**Флаг**: `VICTORY_NO_ADVISOR=1` (по образцу `LARP_NO_ADVISOR`).

### 3.3 Live-применение layer-side настроек — БРАТЬ ИДЕЮ (свой канал)

**Механизм larp**: `ours(target, value)` (`settings.rs:338-370`) — диспетчер layer-side опций в
`ask()`-функции GPU-модулей (`sharpen::ask`, `planes::ask_exposure`, `dlssfg::ask`, `reflex::set`,
`cardmem::ask_texture_drop`, `hud_layout::ask_*`, `i18n::set_language`). Все — атомик/очередь запросов,
потребляемые на render/present-пути; `ours_status()` (:401-414) возвращает строку статуса для меню.
F10 лишь вызывает этот диспетчер; **никакой магии тайтла для группы A не нужно**.

**Наш эквивалент**: `ask_texture_detail` уже есть и live (`resource.rs:1587-1619`); env-переменные.seedят
один раз. Остальных layer-side фич (exposure/sharpen/reflex-тумблер) у нас нет как пользовательских.

**Дизайн интеграции** (вариант A из §2.3):
1. Канал: именованный pipe (`\\.\pipe\victory-live-<pid>`) либо простой файл `live.toml` рядом с кэшем,
   который runtime перечитывает фоновым потоком раз в ~0.5–1 с (не на render-потоке). Pipe чище (без
   дисковых гонок), файл проще и переживает перезапуск лаунчера. Рекомендация: файл + атомарная замена
   (write-temp-rename), т.к. у нас уже TOML-культура.
2. Runtime: маленький модуль `live.rs` в `apps/victory`/`victory-hle`: парсит ограниченный набор ключей
   (`texture_detail`, позже `fg_frames`, `exposure`, …), вызывает существующие `ask_*`. Ключи, требующие
   рестарта, игнорируются с логом (честная деградация, как `Opt::when` у larp).
3. Лаунчер: на вкладке «Графика» слайдер «Детализация текстур (live)» + кнопка «Применить в игре»
   (пишет файл/pipe; пишет и в TOML для следующего запуска). Статус «игра запущена (PID)» лаунчер уже знает.
4. Персистентность: применённое live-значение записывается в TOML, чтобы следующий старт совпадал.

**Объём работ**: ~5–15 KB (канал + polling + UI-контрол + тесты парсера). Первая итерация — только
`texture_detail` (атомик готов). **Зависимость от билда: нет.** **Риски**: применение в середине кадра —
безопасно (атомик читается при следующем запросе view); гонка «лаунчер пишет, runtime читает» — решается
атомарной заменой файла; не расширять набор ключей без явной live-готовности каждого (иначе тихие no-op).
**Флаг**: `VICTORY_LIVE=0` — глушить канал (по умолчанию включён, т.к. без файла ничего не происходит).

### 3.4 Локализация — ОТЛОЖИТЬ (en — по запросу; 11 языков не брать)

**Механизм larp**: `locales/*.json` (11 языков, 425 KB) **компилируются в бинарь** на build.rs
(`larp-core/build.rs`, собственный JSON-парсер без serde, 10 KB) → `include!(OUT_DIR/locales.rs)`
(`i18n.rs:23`). Каталог — сортированный массив пар, бинарный поиск (:17-20); выбор языка — атомик-индекс
(:26), `initialize(explicit)` (:73): `--lang` > `LARP_LANGUAGE` > OS (`GetUserPreferredUILanguages`,
:93-116) > en-fallback; `set_language` (:83) — live-переключение из F10. Нормализация тегов
(`en_US.UTF-8`→en, `zh-HK`→zh-TW, алиасы), тесты полноты каталогов и плейсхолдеров (:283-325).
`display_width` (:179-202) — CJK-ширина для сетки overlay. Протокол/значения опций остаются английскими.

**Наш эквивалент**: нет. Лаунчер — русский захардкожен в `ui.rs`; runtime-консоль — английский.

**Вердикт**: ОТЛОЖИТЬ. Аудитория сейчас русскоязычная; 11 языков — 425 KB контента, который нужно
поддерживать (каждая новая строка UI × 11). Если появится запрос на международное распространение —
брать **механизм** (он компактный, ~21 KB, и live-переключение пригодится для overlay из §3.5) и только
**ru+en** каталоги. Флаг: `VICTORY_LANG` / `--lang` по образцу `LARP_LANGUAGE`.
**Зависимость от билда: нет.** Риски при переносе: полнота каталогов (их тест-инвариант «каждый язык
переводит все ключи» — брать обязательно), ширина CJK-глифов если брать zh.

### 3.5 Мини perf-overlay (F9) — ОТЛОЖИТЬ

**Механизм larp** (`overlay/perf.rs`, 25 KB): три размера по F9 (off/small/medium, `Size::of` :28-36);
small — одна строка (rate, frame time, 1% low), medium — полная панель: FPS тайтла и FG, график времён
кадров, 1%/0.1% low и longest за минуту, busy GPU, память процесса/карты (use/kept/budget), пулы слоя
(`hostmem`), pipelines made/making. Скрытая панель = 1 атомик на present + опрос F9 раз в 50 мс
(`GetAsyncKeyState(0x78)`, :73-99); показанная — 4 обновления/с из атомиков, без локов submission-пути
(:13-16). Старт с `LARP_PERF_OVERLAY=mini|1|medium`; внешний вид (угол, прозрачность, цвет) — `panels.rs`,
меняется live из меню. Рендер — CPU-paint (`painted.rs`) + upload buffer + CopyTextureRegion (§2.1).

**Наш эквивалент**: нет overlay; диагностика — консольные логи, `census`, `inspect`, tracy (`victory-tracy`),
capture/replay. Для замеров A/B панель в игре удобнее alt-tab'а к логу.

**Вердикт**: ОТЛОЖИТЬ после live-канала (§3.3). Если брать — портировать **только** perf+font+painted
(~40 KB) и рисовать в нашу present-плоскость (`host.rs:15647` уже умеет альфа-композитинг overlay-плоскости),
без меню/ share/extra. Шрифт larp — ASCII-only; для русской панели нужно расширить глифы (кириллица ~66
знаков) или рисовать GDI-текстом (как look.rs). Флаг: `VICTORY_PERF_OVERLAY=mini|1`, хоткей F9
(учесть: F10/F9 у нас сейчас уходят тайтлу через lifecycle `SC_KEYMENU` — `lifecycle.rs:544,1241`;
перехват хоткеев делать в нашем gameinput-опросе, по образцу larp).
**Зависимость от билда: нет** (всё хостовое). Риски: новый код в present-пути (держать «скрыто = 1 атомик»),
стоимость CPU-paint при 4K (только при смене содержимого, 4 Гц — приемлемо).

### 3.6 Settings-manager hook / live-поля тайтла — ОТЛОЖИТЬ

**Механизм larp**: см. §2.1–2.2 (applying/asking, `When::Reset` через frame reset тайтла). Дополнительно
нужен detour-движок (`larp-loader/src/detour.rs` 23 KB + `callhook.rs` 15 KB, iced-x86 для длины
инструкций, entry-сигнатуры, RIP-relative фиксы).

**Наш эквивалент**: статические патчи образа до запуска (`victory-loader/{resolution,frame_rate,console_insn}.rs`)
— сайт-байты сверяются, но трамплинов/runtime-хуков внутренних функций тайтла нет. `KNOWN_BUILDS` пуст
(`victory-game/src/lib.rs:18`), идентификация — по BLAKE3 в run.rs.

**Вердикт**: ОТЛОЖИТЬ. Это единственный путь к группе B (§2.2), offset'ы известны для нашего билда 1:1
(`hooks.rs:1811-1826`), но: (1) нужен detour-движок (~38 KB порта + iced-x86 — новая зависимость);
(2) большинство полей — «untested» даже у larp (эффект на хосте не проверен), переносить вслепую —
визуальные регрессии; (3) ценность против нашего статического патча frame_rate — только live-переключение,
которое для FPS-cap редко нужно в игре. Возвращаться, если появится подтверждённый сценарий
(например, live-переключение качества RT-теней для A/B без перезапуска) — тогда брать хук менеджера +
`applying`/`asking` + минимальный реестр проверенных полей (frame_rate, gamma, motion_blur), не 103 опции.
**Зависимость от билда: полная** (RVA+сигнатуры одного exe). Риски: гонки с job-graph тайтла (larp решает
условием needs_update до очереди update — образец обязателен), деградация без хука должна быть честной
(как `Opt::when(live=false)` → Start).

### 3.7 Полный F10 + prompts — НЕ-БРАТЬ

- **F10 целиком** (270 KB + реестр 38 KB): дублирует наш 6-вкладочный лаунчер; уникальная ценность (live)
  извлекается дешевле (§2.3, §3.3). Controls-вкладка (rebind, sensitivity, invert, keyboard driving)
  зависит от `gameinput::mouse` — части отсёянного ~700 KB input-блока (аудит §4 строка 662).
  «Новый вид» — GDI-зависимость (Bahnschrift/Verdana), 74 KB только раскладки. Share/extra (экспорт ini,
  start-опции, nv-profile-строка) — у нас TOML + кнопки nv-profile уже есть. Input-swallow машина
  (`Swallow`, rebind-swallow, dialog-release, #1254) — тонкие баги ввода, которые нам не нужны.
- **prompts** (135 KB: `prompts.rs` 40 KB + `hook.rs` 23 KB + `playstation.rs` 58 KB + `font.rs` 13 KB):
  перерисовка иконок кнопок в UI-movie тайтла (Xbox→PS/кейкапы) через хук указателя адреса movie
  (`hook.rs:1-9`), парсинг GFX-контура (`larp-formats::gfx`), лимиты 256 KB/movie, 8 redraws.
  Build-зависимо («Series 1.0.2.1»), контентная косметика. У нас DualSense/DS4 raw HID уже есть
  (`gameinput.rs:1-8`), промпты не меняем — и не должны (политика asset-policy). **НЕ-БРАТЬ.**

### 3.8 Моды: ASI / winmm-proxy / LARP_HOST_NAME / MFG Unlocker — НЕ-БРАТЬ

**Механизм larp** (`apps/larp/src/mods.rs`, 33 KB):
- `mods\` loader: все `.dll`/`.asi` из `<root>\mods`, `<exe-dir>\mods`, `%LOCALAPPDATA%\larp\mods`,
  дедуп по имени, сортировка; `.asi` рядом с `ViceHook.dll` оставляются хосту (он грузит их сам из
  `%TEMP%`-копий для reload), при неудаче хоста — грузятся сами (`load_folders`, :314-363).
  `LARP_NO_MODS=1` — выключить (:368).
- `winmm.dll` delay-loaded (`apps/larp/build.rs:50-57`), прокси рядом с exe грузится первым по полному
  пути — чтобы сторонние прокси (MFG Unlocker и т.п.) успели встать до D3D12/Streamline.
- **MFG Unlocker** (`load_mfg`, :184-263): внешний DLL (winmm/MFGUnlocker) или встроенный native-анлок
  2x–6x на RTX 40/50; выбор Streamline-бэкенда (`fg_choice`), предупреждения о missing files,
  Ampere/Turing-конфликт NGX-detours (`0xBAD00004`, #818/#1080).
- **`LARP_HOST_NAME`** (`host_name.rs`, 11 KB): на время загрузки модов подменяет `FullDllName`/`BaseDllName`
  записи главного модуля в `PEB.Ldr` — моды, проверяющие `GetModuleFileNameW(NULL)` в `DllMain`,
  видят «знакомый» хост; потом имя возвращается. По сути — имперсонация другого процесса.

**Наш эквивалент**: `load_mods()` (`apps/victory/src/main.rs:396-431`) — чистый opt-in DLL-loader из
`%LOCALAPPDATA%\victory\mods`, без ASI/прокси/имперсонации, каждый load логируется, ошибка не фатальна.

**Вердикт**: НЕ-БРАТЬ ASI/winmm/HOST_NAME/MFG. Обоснование:
- **Безопасность**: загрузка произвольных DLL/ASI — готовый вектор малвари; PEB-подмена имени — красный
  флаг для AV/античитов; winmm-прокси рядом с exe — классический DLL-hijacking паттерн.
- **DMCA/политика**: их же AGENTS.md запрещает game-content mods; трейнеры/репаки — вне scope. Наш
  asset-policy и цель (perf/стабильность) — тем более.
- **Функционально**: наш минимальный loader уже покрывает легитимный сценарий «положить DLL в папку».
  MFG-анлок 2x–6x у нас решается своим FG-путём (`VICTORY_FRAMEGEN_FRAMES` до 6, `streamline.rs:445-454`).
- **Малое улучшение (брать)**: добавить `VICTORY_NO_MODS=1` (kill-switch по образцу `LARP_NO_MODS`) и
  документировать папку mods в README лаунчера — ~10 строк.
**Зависимость от билда**: loader — нет; MFG/ASI-хосты — да (offset'ы тайтла/NGX). **Флаги не брать**:
`LARP_HOST_NAME`, `LARP_MFG_UNLOCKER*`, `LARP_NO_MODS` (заменить на `VICTORY_NO_MODS`).

### 3.9 Трейнер-страница Z-ROX (LARP_TRAINER) — НЕ-БРАТЬ

**Механизм larp** (`gameinput.rs:1921-1992` `menu_share` + `modules/mod.rs:76-97` `trainer()`):
при `LARP_TRAINER=1` `VirtualAlloc` коммитит 4 KB страницу по **фиксированному адресу**
`0x5A52_4F58_0000` («ZROX» в адресе, magic `0x5A52_4F58`). Структура `Page { magic, version, buttons,
menu_open, heartbeat }` (атомикы). Слой публикует туда кнопки хост-падов; пока стороннее чит-меню
(Z-ROX trainer) пишет `menu_open=1` и heartbeat, кнопки навигации меню (D-pad, A, B, LB, RB)
**удерживаются от тайтла** — чтобы навигация в чит-меню не двигала игру. Heartbeat замолк >1 с — hold
снимается. Порт из Darner/Zettrox `cgbj-controller-hold.patch` (GPL-3.0). Адрес занят — страница не
маппится, ничего не меняется.

**Наш эквивалент**: нет; и не нужен. **Вердикт**: НЕ-БРАТЬ. Это **совместимость со сторонним чит-меню**,
а не «трейнер» как фича слоя: (1) вне нашей цели (perf/стабильность, single-player); (2) читерство в
онлайне — баны/репутация; (3) фиксированный адрес в адресном пространстве тайтла может конфликтовать
с его аллокациями (у larp guard есть, но риск ненулевой); (4) тянет за собой поддержку протокола
чужого мода. Единственная переносимая идея — «heartbeat-timeout для внешних страниц» — нам негде применить.
**Флаг `LARP_TRAINER` не брать.**

---

## 4. Рекомендация: что брать, что отложить, что не брать

### Брать (сейчас, малой ценой, без build-зависимости)

1. **zip-logs** (§3.1): `victory zip-logs` + кнопка лаунчера. Порт ядра sanitize+Store-zip (~20 KB),
   наши источники (`crashes.log`, `last-run-prof-rt.log`, TOML, сводка). Прямая польза для баг-репортов
   (культура `docs/bug-journal.md`), ноль рисков для тайтла.
2. **advisor** (§3.2): SMBIOS Type 17 XMP/EXPO-детект + авто-предупреждение о shader heap при старте.
   ~5 KB порта, read-only, без админа. Реальная perf-польза аудитории (RAM-профиль — типичная причина
   низких 1% low; heap — Device Lost). Флаг `VICTORY_NO_ADVISOR`.
3. **Live-канал launcher→runtime для layer-side настроек** (§3.3): первая итерация — `texture_detail`
   (атомик `ask_texture_detail` уже готов и помечен «launcher slider will call it»). Файл `live.toml` +
   фоновый polling + слайдер в лаунчере. ~5–15 KB. Это извлечение главной ценности F10 **без F10**.
4. **Микро-улучшение mods** (§3.8): `VICTORY_NO_MODS=1` kill-switch для нашего существующего loader'а.

### Отложить (по запросу/после базы)

5. **Мини perf-overlay F9** (§3.5): после live-канала; порт perf+font+painted (~40 KB) в нашу
   present-плоскость; ASCII-шрифт (кириллицу расширить при надобности). Диагностика без alt-tab.
6. **Локализация en** (§3.4): только при запросе на международное распространение; механизм larp
   (compile-time каталоги, атомик, OS-detect) брать как образец, ru+en, не 11 языков.
7. **Settings-manager hook + live-поля тайтла** (§3.6): только при подтверждённом сценарии и появлении
   detour-инфраструктуры; минимальный реестр проверенных полей (frame_rate/gamma/motion_blur), не 103 опции;
   «untested»-поля не переносить вслепую.
8. **Экспорт/импорт настроек**: у нас TOML — отдельный формат не нужен; идею sanitize machine-specific ключей
   использовать в zip-logs.

### Не брать

9. **Полный F10** (меню/look/share/extra, 270 KB + реестр 38 KB): дублирует лаунчер, тянет input-блок,
   GDI/i18n/swallow-поверхность; live-ценность извлекается п.3 дешевле.
10. **prompts** (135 KB): контентная косметика тайтла, build-зависимый UI-хук, вне asset-policy.
11. **ASI/winmm-proxy/LARP_HOST_NAME/MFG Unlocker** (44 KB+): безопасность (DLL-hijacking, PEB-имперсонация),
    DMCA-политика, вне цели; наш чистый DLL-loader уже есть.
12. **LARP_TRAINER / Z-ROX hold page** (~3.5 KB): совместимость с чит-меню — вне scope, онлайн-риски,
    фиксированный адрес в пространстве тайтла.

### Порядок и зависимости

```
(1) zip-logs ── независимо, можно сразу
(2) advisor ── независимо, можно сразу (heap-часть рядом с существующим nv-profile)
(3) live-канал (texture_detail) ── независимо; база для (5) хоткеев и будущих live-опций
(4) VICTORY_NO_MODS ── тривиально, сразу
(5) perf-overlay F9 ── после (3); интегрируется в present-плоскость host.rs
(7) manager-hook ── только после появления detour-движка; не блокирует ничего выше
```

Все пункты «брать» не требуют хуков тайтла, не зависят от билда (кроме п.7, отложенного), не добавляют
C#-лаунчеров и не нарушают инварианты аудита. Суммарная цена рекомендуемого пакета ≈ **25–45 KB нового
кода** против ~960 KB полного UX-блока larp — при извлечении большей части практической ценности
(упаковка логов, hardware-предупреждения, live-переключение ключевых опций).
