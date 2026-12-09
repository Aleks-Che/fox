# C — Визуальные / display-удобства: larp-main против наших (ветка windows10)

Исследование по запросу пользователя: аудит `docs/larp-main-audit-report.md` §4 (строка 661)
отсеял визуальные UX-фичи как «не оптимизации, брать по запросу». Запрос поступил — здесь
оценка переносимости каждой фичи, вердикты и дизайн интеграции. Только анализ; исходники не менялись.

## Ключевой факт о билде (влияет на все вердикты)

**Оба репозитория таргетят ОДИН И ТОТ ЖЕ билд тайтла**: Series X `game_scarlett_master.exe` 1.0.2.1,
BLAKE3 `b99f876b74d4a77f…`:

- наш: `crates/victory-loader/src/lib.rs:74-76` (`BUILD_1_0_2_1`), `apps/victory/src/native_1440p.rs:25` (`RETAIL_BUILD`, полный хеш `b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93`);
- larp: `larp-main/crates/larp-loader/src/hooks.rs:6-7` — тот же `BUILD_1_0_2_1 = "b99f876b74d4a77f"`.

Следствия:
1. Shader-хеши и сигнатуры draw-call'ов larp (HUD/радар) **применимы к нашему билду напрямую** —
   прецедент уже есть: наш `crates/victory-gpu/src/streamline.rs:1871` использует тот же хеш
   `0602c2384acbb3b2` (interface composite), что и larp `draw.rs:6573`.
2. Смещения тайтла larp (settings-блок `+0x638/+0x63C/+0x640`, хуки `frame_settings_mgr_apply`)
   относятся к тому же образу. Но **архитектуры разные**: larp правит настройки runtime-хуком
   (`larp-hle/src/settings.rs:1043 applying`), мы — статическим патчем образа до маппинга
   (`native_1440p.rs:36-73`, byte-checked, другой билд отвергается). Перенос фич, зависящих от
   settings-хука, требует либо своего хука, либо адаптации под наш статический путь.
3. Контентные сигнатуры (интро-ролик 3840x2160x450 кадров) — от ассетов того же билда, совпадают.

Важная поправка к постановке задачи: **`LARP_DARK_TITLE` — это НЕ яркость игры**, а тёмная
тема заголовка окна Windows (`DwmSetWindowAttribute(DWMWA_USE_IMMERSIVE_DARK_MODE)`).
Яркость — это `LARP_EXPOSURE`. Ниже они разобраны раздельно.

Что у нас уже есть (не предлагается повторно): `VICTORY_DISPLAY_MODE` (`dxgi.rs:230-249`),
`VICTORY_FIT_BARS` (`host.rs:16238-16284`, `compose.rs`, лаунчер-чекбокс `config.rs:1324-1326`),
ultrawide/16:10 (`run/display.rs`, `native_1440p.rs`), tearing (`host.rs:15233-15237, 16085-16096`),
dpi_aware. `pre_exposure` (`streamline.rs:192,1785`) — параметр FSR-апскейлера, НЕ user-яркость;
exposure-таргеты в `capture.rs:634` — внутренние цели экспонометрии тайтла. `VICTORY_HDR_CLAMP`
(`victory-shader/src/emit/lower.rs:216-220`) — клэмп float-выходов шейдеров, к HDR-output отношения не имеет.

---

## 1. Таблица вердиктов

| Фича larp | Механизм (кратко) | Наше состояние | Привязка к билду 1.0.2.1 | Вердикт | Эффект | Объём |
|---|---|---|---|---|---|---|
| `LARP_HDR` / `LARP_HDR_MAX_NITS` / `LARP_HDR_PAPER_WHITE` | HDR10: тайтл сам рендерит PQ, слой — color space swap chain + композиция SDR UI | SDR-заглушка (`try_enable_hdr` → 2) | Нет смещений; HDR-рендер тайтла того же билда | **LARP-BETTER** | Настоящий HDR10 на HDR-дисплеях | **Крупный** (~400-500 строк + HDR-железо для проверки), §3 |
| `LARP_EXPOSURE` | Post-process яркость ±2 EV на финальном кадре (present-композиция) | Нет user-яркости вообще | Нет (пост-обработка готового кадра) | **LARP-BETTER** | Яркость без перезапуска тайтла/настроек игры | Малый-средний (~100-150 строк) |
| `LARP_DARK_TITLE` | Тёмный заголовок окна (DWM), авто по теме Windows | Нет (`DwmSetWindowAttribute` не используется) | Нет | **LARP-BETTER** (косметика) | Окно не слепит белым заголовком в тёмной теме | Очень малый (~120 строк) |
| `LARP_SKIP_INTRO` / `LARP_SKIP_BINK` | Обёртки импортов Bink DLL: ролик «перематывается» на последний кадр | Нет (модуля bink нет) | Нет смещений; контентная сигнатура интро (3840x2160x450) того же билда | **LARP-BETTER** | Старт сразу в меню; пропуск логотипов | Малый (~420 строк порта, из них ~140 тесты) |
| `LARP_HUD_PLACEMENT` / `LARP_HUD_SCALE` | Viewport-хук радарных draw-call'ов (shader-хеши + сигнатуры CB) на native ultrawide | Нет | **Да**: хеши `2372f66e…`, `67e814f3…`, `46447d58…`, радар 994x624 fmt 87, константы stencil-квада — всё того же билда | **LARP-BETTER**, но experimental | Радар у краёв экрана / масштаб 50-150% на ultrawide | Средний (~250-350 строк + верификация капчурами) |
| `LARP_STRETCH` | Отключает aspect-viewport → растяжка на всё окно | `VICTORY_FIT_BARS=0` уже растягивает (`host.rs:16245`), чекбокс лаунчера есть | Нет | **EQUIVALENT** | — (уже есть) | 0 (не переносить) |
| `LARP_NO_TEARING` | Принудительно выключает `ALLOW_TEARING` (flag + present), даже если ОС поддерживает | Tearing авто-включается, toggle нет (`host.rs:16085-16096`) | Нет | **COMPLEMENTARY** | Убирает tear-полосу в borderless/direct-flip; альтернатива для VRR-конфликтов | Очень малый (~10-20 строк) |

Итого: 5 переносов (HDR10, exposure, dark-title, skip-intro/bink, HUD), 1 эквивалент (stretch),
1 дешёвое дополнение (no-tearing toggle).

---

## 2. Разбор по фичам

### 2.1 HDR10 output (`LARP_HDR`, `LARP_HDR_MAX_NITS`, `LARP_HDR_PAPER_WHITE`)

Вынесен в отдельный §3 (крупная фича).

### 2.2 `LARP_EXPOSURE` — яркость финального кадра (±2 EV)

**Механизм larp.** Чисто пост-обработка на present, тайтл не трогается:
- `larp-gpu/src/planes.rs:90-106` — `EXPOSURE_EV: AtomicU32` (биты f32), `ask_exposure(ev)`
  (клэмп −2..+2), `exposure_active()` (|EV| > 1e-4).
- `planes.rs:35-87` (шейдер `SOURCE`): если `exposure_mul != 1.0` — SDR-ветка
  `pow(col, 2.2) * mul → pow(1/2.2)` (линейный свет, не gamma-space), HDR-ветка
  `pq_to_linear → * mul → linear_to_pq` (flags & 1).
- `planes.rs:376` — `exposure_mul = if blend { 1.0 } else { exposure_ev().exp2() }`:
  **применяется только к базовой (сцене) плоскости, UI-плоскость не трогаем** — HUD остаётся
  нормальной яркости.
- `larp-gpu/src/host.rs:17139-17141` — при активном exposure базовая плоскость идёт через
  draw-пасс вместо прямого copy.
- Источники значения: env при старте (`larp-hle/src/settings.rs:239-246 env()`), live-слайдер
  F10 (`larp-game/src/settings.rs:379-402`, шаг 0.25 до ±1, далее 0.5;
  `larp-hle/src/settings.rs:352` → `planes::ask_exposure`).

**Наше состояние.** User-яркости нет. `pre_exposure` в `streamline.rs:192,1785` — входной
параметр FSR (экспозиция тайтла для апскейлера), не аддитивная яркость; exposure-тары
`capture.rs:634` — внутренние 1x1 float-цели тайтла. Наш present
(`host.rs:15649-15902 present_planes`): одна плоскость без letterbox → **прямой copy** в
back buffer (шейдерного пасса нет); composite-пасс (`compose.rs`) включается только для
двух плоскостей или FIT_BARS. В `compose.rs:14-40` уже есть режим `single` (одна плоскость
в полосы) — готовая точка расширения.

**Дизайн интеграции.**
- Флаг: `VICTORY_EXPOSURE=<EV>`, диапазон −2.0..+2.0, дефолт `0.0` (выкл, поведение как сейчас).
  Читать один раз при старте (`OnceLock<f32>`), клэмп + trim (учесть cmd-пробелы как larp `hdr.rs:33-35`).
- Новый модуль или секция в `compose.rs`: `exposure_ev()`, `exposure_active()` (~30 строк,
  аналог `planes.rs:90-106`).
- `compose.rs` шейдер: добавить 5-й root-constant `exposure_mul` (сейчас 4: `span.xy, fitted, single`,
  `compose.rs:19,257-263`); SDR-ветка `pow(2.2) → *mul → pow(1/2.2)` только для scene-сэмпла,
  overlay не множить (как larp `blend → 1.0`). Root signature: `Num32BitValues: 4 → 5` (`compose.rs:100`).
- `host.rs present_planes`: при `exposure_active()` включать composite-пасс и для одной
  плоскости (`single`-режим уже есть: `composite = Some((texture, …, view, view))`,
  формат back buffer остаётся `swap_format(desc.Format)` — НЕ форсить RGBA8, см. ниже).
- Лаунчер: слайдер/поле «Яркость (EV)» → env (`apps/victory-launcher/src/config.rs`,
  паттерн `fit_bars:1324-1326`). Live-изменение без перезапуска — вне scope (у нас нет F10/IPC;
  у larp это даёт F10-меню, которое мы осознанно не переносим — аудит §4 строка 648).

**Риски (визуальные).** +EV клиппит хайлайты (saturate) — ожидаемо, как у larp; −EV уводит
в чёрное. Gamma-space умножение (наш текущий blend `compose.rs:38` сделан в gamma) дало бы
неправильную середину — exposure делать строго в линейном свете (pow 2.2), как larp.
Двойного exposure с FSR `pre_exposure` нет (тот про вход апскейлера). При активном exposure
каждый кадр идёт через draw-пасс вместо copy — микроскопический GPU-оверхед (fullscreen-quad),
при EV=0 путь не меняется.

**Привязка к билду:** нет. **Объём:** ~100-150 строк + тесты (клэмп, single-режим, mul=1 при EV=0).
**Вердикт: LARP-BETTER**, брать.

### 2.3 `LARP_DARK_TITLE` — тёмный заголовок окна (НЕ яркость игры)

**Механизм larp.** `larp-hle/src/modules/theme.rs` (111 строк, порт из Darner):
- `Mode::Auto/Dark/Off` из env (`auto`/unset → следовать теме Windows, `1` → всегда тёмный,
  `0` → не трогать) — `theme.rs:13-29`.
- Тема читается из реестра: `HKCU\…\Themes\Personalize\AppsUseLightTheme` (`theme.rs:43-58`).
- `DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE /*20*/, …)` с fallback на
  атрибут `19` для старых Win10 (`theme.rs:68-73`), затем `SetWindowPos(SWP_FRAMECHANGED…)`
  чтобы заголовок перерисовался (`theme.rs:77-91`).
- Вызовы: `lifecycle.rs:286` при subclassing окна тайтла + `lifecycle.rs:336-338` на
  `WM_SETTINGCHANGE` с `lparam == "ImmersiveColorSet"` (смена темы на лету, `theme.rs:95-110`).

**Наше состояние.** Ничего: `DwmSetWindowAttribute`/`IMMERSIVE_DARK` в наших crates не
встречаются. Инфраструктура готова: `victory-hle/src/modules/lifecycle.rs:324-336 hook(hwnd)`
(subclassing окна тайтла) и `window_proc` (`lifecycle.rs:503-562`) — те же точки, что у larp.

**Дизайн интеграции.**
- Новый `crates/victory-hle/src/modules/theme.rs` — порт ~1:1 (windows_sys уже используется
  в lifecycle/display).
- Флаг `VICTORY_DARK_TITLE=auto|1|0`, дефолт `auto`.
- Вызов `theme::apply(hwnd)` в `hook()` (`lifecycle.rs:328`); ветка `WM_SETTINGCHANGE` →
  `apply_for_setting` в `window_proc` (match `lifecycle.rs:509`).
- Лаунчер-чекбокс опционально; косметика, можно только env.

**Риски.** Только косметические: на очень старых Win10 атрибут не поддержан — оба вызова
молча провалятся (larp это переживает). На fullscreen/borderless (`VICTORY_DISPLAY`) заголовка
нет — эффект нулевой, вреда нет. **Привязка к билду:** нет. **Объём:** ~120 строк + 2 вызова.
**Вердикт: LARP-BETTER** (дешёвая косметика), брать в третью очередь.

### 2.4 `LARP_SKIP_INTRO` / `LARP_SKIP_BINK` — пропуск интро/роликов

**Механизм larp.** `larp-hle/src/modules/bink.rs` (410 строк; идея XCL PR #1053, код написан
заново для VIctory-лоадера, форки CuteBooty/victory-8gb и lobomfz/VIctory-xmem — т.е. родня
нашей линейки):
- DLL тайтла (`Bink2Scarlett.dll`) остаётся загруженной и открывает ролики как обычно;
  обёртки bindsятся на 9 импортов player-loop'а (`NAMES`, `bink.rs:86-96`: BinkClose, BinkWait,
  BinkShouldSkip, BinkDoFrame, BinkDoFrameAsync, BinkDoFrameAsyncMulti, BinkDoFrameAsyncWait,
  BinkNextFrame, BinkGoto) через `ImportResolver`-обёртку `SkipMovies` (`bink.rs:248-268`).
- Пропуск = «перемотка»: при первом вызове на ролик `skipped()` (`bink.rs:173-212`) пишет
  `frame_num = last_frame_num = frames` прямо в структуру ролика; обёртки отвечают
  «декодирование завершено» (`wait→0, do_frame_async→1, next_frame→0`, `bink.rs:237-244`),
  DLL больше не вызывается до `BinkClose`. Собственный end-of-movie check тайтла сразу
  заканчивает ролик. Никаких хуков кода тайтла/смещений — только ABI Bink DLL.
- Режимы (`bink.rs:40-63`): `LARP_SKIP_BINK=1` — не-зацикленные (логотипы, интро),
  `all` — и зацикленные (фон меню останется тёмным); `LARP_SKIP_INTRO=1` — только первый
  ролик, и только если он сигнатуры `INTRO = (3840, 2160, 450)` (`bink.rs:51,185-190`);
  тайтл открывает ролики из памяти, имён нет, поэтому опознавание по размеру/длине.
- Решение на ролик — один раз, когда looping-флаг устоялся (`BinkSetWillLoop` может менять
  после открытия); `WILL_LOOP = 0x80` в `open_flags` (+0x20 структуры `Movie`, `bink.rs:68-83`).
- Ограничения (честно задокументированы): экспорты, найденные через `GetProcAddress`, не
  оборачиваются; второй Bink DLL не оборачивается (`bink.rs:148-152`).
- Подключение: `apps/larp/src/run.rs:116-118` — `SkipMovies { inner: &with_dlls }` перед
  `bind_imports` exe и DLL.

**Наше состояние.** Модуля bink нет (`grep bink` по crates — пусто; `Bink2Scarlett.dll`
упоминается только в тесте отсутствующих DLL `apps/victory/src/run.rs:867`). Архитектура
импортов идентична: `victory-loader/src/resolve.rs:31 ImportResolver`, `Provenance::Title`,
`WithTitleDlls` — порт ложится один в один.

**Дизайн интеграции.**
- Новый `crates/victory-hle/src/modules/bink.rs` — порт с переименованием `LARP_→VICTORY_`,
  `larp_loader→victory_loader`; `larp_core::switch::word_in` у нас нет — локальный парсер
  на 5 строк (trim + match "0"/"1"/"all").
- Флаги: `VICTORY_SKIP_INTRO=0|1` (дефолт 0), `VICTORY_SKIP_BINK=0|1|all` (дефолт 0).
- Подключение в `apps/victory/src/run.rs`: обернуть `with_dlls` (строка 378, после
  `BuilderWatch`) перед `bind_imports` DLL (392) и exe (400); **и** резолвер поздно загружаемых
  DLL (`run.rs:770-779`) — у larp это покрыто тем же `SkipMovies` в цепочке.
- Лаунчер: чекбокс «Пропускать интро» → `VICTORY_SKIP_INTRO=1`.

**Риски.** Визуальные: `all` оставляет фон меню тёмным (документированное поведение, не баг);
пропуск ролика, который тайтл использует как тайминг-заглушку загрузки, теоретически может
показать меню раньше готовности — larp это эксплуатирует безопасно (тайтл сам проверяет конец ролика).
Сигнатура интро (3840x2160x450) — контентная, от того же билда/ассетов; на другом билде
`SKIP_INTRO` просто ничего не найдёт (fail-safe), `SKIP_BINK=1` продолжит работать по
looping-флагу. **Привязка к билду:** практически нет (ABI Bink + контент того же билда).
**Объём:** ~410 строк порта (включая ~140 строк тестов, которые тоже переносимы) + ~10 строк
подключения. **Вердикт: LARP-BETTER**, брать одним из первых.

### 2.5 `LARP_HUD_PLACEMENT` / `LARP_HUD_SCALE` — радар на ultrawide

**Механизм larp.** Двухуровневый, experimental:
- `larp-gpu/src/hud_layout.rs` (140 строк): `EDGES`/`SCALE` атомики (`ask_placement`,
  `ask_scale`, клэмп 0.5..1.5); `active()` (`hud_layout.rs:50-54`) требует
  `NATIVE_OUTPUT` (native ultrawide) и не-дефолтного выбора; `virtual_size()`
  (`hud_layout.rs:60-75`) — виртуальный canvas: centered = 16:9 (3840x2160),
  edges = по аспекту выхода (3440x1440 → 5160x2160), scale делит высоту (больше canvas →
  мельче UI); `viewport()` (`hud_layout.rs:91-110`) — пересчёт viewport радарной группы:
  `left = 0` (edges) или `1920*(1-ratio)` (centered), `TopLeftY = 2160*(1-scale)`,
  `Width = 3840*ratio*scale`.
- `larp-gpu/src/draw.rs:6510-6559 hud_viewport()` — опознавание радарных draw-call'ов:
  цель ровно (3840, 2160, fmt 28), viewport (0,0,3840,2160); stencil-квад начала
  radar-группы — shader hash `2372f66e8b65736f` + константы CB (x ≈ 0.3229167,
  translation ≈ −0.97083336, `draw.rs:6527-6536`); сам минимап — hashes
  `67e814f3c3be6dac` + `46447d58f4954cd1` и источник-текстура **(994, 624, fmt 87)** —
  «isolated radar surface observed in the retail Series X capture» (`draw.rs:6538-6551`);
  часы/глиф мыши идут за радаром до следующей stencil-группы (`hud_radar_group = 2`).
  Viewport подменяется только на опознанных draw'ах, scissor маппится (`set_hud_scissors`,
  `draw.rs:6505-6508`), остальное нетронуто.
- Настройки: `larp-game/src/settings.rs:359-378` (F10, live: `When::Now`), env
  `LARP_HUD_PLACEMENT=centered|screen edges`, `LARP_HUD_SCALE=50%..150%`.
- Сопутствующее: `planes.rs:396-404` — UI-плоскость 16:9 центрируется на ultrawide-выходе,
  когда hud_layout не активен; settings-хук пишет legacy-4K UI flag `+0x638` и размер
  `+0x63C/+0x640` (`larp-hle/src/settings.rs:1004-1017`) — это часть их runtime-пути
  native output, не HUD-фичи как таковой.

**Наше состояние.** Ничего подобного нет. Но инфраструктура draw-перехвата уже есть и
частично использует те же сигнатуры: `draw.rs:6114-6168 native_frontend_viewport`
(roots_ref, `View::Constant(address, 480)`, `read_into`, legacy projection matrix,
`streamline::interface_composite` с хешами `0602c2384acbb3b2/a78d088fa55aa495`,
`streamline.rs:1871`). Т.е. каркас для `hud_viewport` у нас готов.

**Дизайн интеграции.**
- Новый `crates/victory-gpu/src/hud_layout.rs` — порт ~1:1; гейт `active()` заменить с
  `larp_core::NATIVE_OUTPUT` на наш ultrawide-режим (`VICTORY_NATIVE_ULTRAWIDE=1`,
  `run.rs:203`; размер 3440x1440 известен статически).
- `draw.rs`: добавить `hud_viewport()` по образцу larp `draw.rs:6510-6559`, используя наши
  `roots_ref`/`descriptor::view`/`host::read_into`/`resource::host_resource` (аналог
  `host_copy_made`); вызывать в том же месте, где `native_frontend_viewport`
  (`draw.rs:6050-6071`), с приоритетом hud над frontend; scissor-маппинг — отдельная
  функция (~30 строк).
- Флаги: `VICTORY_HUD_PLACEMENT=centered|edges` (дефолт centered),
  `VICTORY_HUD_SCALE=<0.5..1.5>` (дефолт 1.0). Чтение один раз при старте (live-меню у нас нет).
- Опционально: центрирование UI-плоскости в `compose.rs` (аналог `planes.rs:396-404`).

**Риски (визуальные).** Experimental у самих larp. Сигнатуры (3840x2160 HUD-цель, радар
994x624) наблюдались в retail Series X капчуре **их** runtime-пути native output; наш
статический патч (`native_1440p.rs:62-71 UI_VIEWPORT_LOAD`) меняет загрузку viewport
настроек — нужно капчурой подтвердить, что на нашем ultrawide-пути HUD рисуется на том же
4K-canvas и радарные сигнатуры совпадают. Fail-safe дизайн larp (не совпало — viewport не
трогаем) переносится как есть: худший случай — фича просто не работает, не ломает картинку.
Радар может обрезаться scissor'ом при неверном маппинге — проверять скриншотами до/после.
**Привязка к билду:** да (shader-хеши, CB-константы, размер радара) — но билд тот же,
риск низкий; верификация обязательна. **Объём:** ~250-350 строк + капчуры.
**Вердикт: LARP-BETTER**, брать после дешёвых, только для ultrawide-пользователей.

### 2.6 `LARP_STRETCH` — растянуть на весь экран

**Механизм larp.** `planes.rs:304-340 aspect_viewport_for/aspect_viewport`: при несовпадении
аспекта буфера и окна строится aspect-preserving viewport (letterbox/pillarbox);
`LARP_STRETCH=1` (`planes.rs:335`) → viewport не строится, картинка растягивается.
Настройка меню `stretch` (`larp-hle/src/settings/extra.rs:173`, `apps/larp/src/run.rs:905`).

**Наше состояние.** `VICTORY_FIT_BARS=0` выключает полосы → растяжка (`host.rs:16245`,
`fullscreen_output_size`; `compose.rs fit_span` при `fitted=0` сэмплит на весь quad).
Чекбокс лаунчера уже есть (`config.rs:1324-1326`, тест `config.rs:2055,2131`).
Различия: larp строит aspect-viewport на каждый plane-draw во всех режимах окна; наши
полосы — только fullscreen (`VICTORY_DISPLAY=fullscreen`), в windowed растяжкой занимается
DWM. Функционально для пользователя то же самое: «хочу без полос» → один флаг.

**Вердикт: EQUIVALENT. SKIP** — нового флага не нужно, `VICTORY_FIT_BARS=0` покрывает.
Не предлагать повторно.

### 2.7 `LARP_NO_TEARING` — принудительный vsync-toggle

**Механизм larp.**
- `larp-gpu/src/host.rs:17390-17392` — env `1|on|true`;
  `host.rs:17434-17437` — `TEARING = !no_tearing && !oversized && CheckFeatureSupport(...)`:
  выключает и `DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING`, и `DXGI_PRESENT_ALLOW_TEARING`.
- Бонус-защита: `host.rs:17395-17428` — swap chain больше монитора (напр. 4K на 1440p@240 DSC)
  → tearing авто-выключается (`OVERSIZED_SWAPCHAIN`), иначе «No Signal» на Alt+Enter.
- `host.rs:18639-18641` — `LARP_NO_TEARING` также форсит borderless в DWM Composed Flip
  (окно на 1px короче монитора) — борьба с tear-полосой в focused borderless/direct-flip.
- Док: `docs/environment-variables.md:54` — «Use when focused borderless/direct-flip
  presentation shows a tear band; leave unset when relying on VRR. Does not change the frame-rate cap».

**Наше состояние.** Tearing есть и авто-включается (`host.rs:16085-16096`:
`allow_tearing = !fsr_asked && fg_proxy.is_none() && CheckFeatureSupport`),
`presents_tearing` сбрасывается при отказе (`host.rs:15236-15237`), resize сохраняет
flag (`host.rs:15755-15759`). **Пользовательского выключателя нет**; oversized-защиты нет.

**Дизайн интеграции.**
- Флаг `VICTORY_NO_TEARING=1` (дефолт unset/off — текущее поведение не меняется).
- `host.rs presenter()` (~16085): `let allow_tearing = !no_tearing && …` — 3-5 строк;
  `presents_tearing` наследует `allow_tearing` (16181), resize уже корректен.
- Опционально (отдельным коммитом): oversized-guard larp `host.rs:17395-17428` — это
  стабильность (No Signal на DSC-мониторах), а не визуал; у нас monitor_sizes уже есть
  (`host.rs:16289-16314`), переиспользовать.
- Borderless-1px трюк larp (`host.rs:18639+`) — НЕ тащить первым шагом: у нас свой
  `apply_display` (`lifecycle.rs:382+`), и 1px-short имеет побочки с taskbar (larp сам
  оговаривает Windows 11 auto-hide регрессии). Начать с чистого toggle.

**Риски.** Визуальные: tearing выключен → возможен judder при fps ≠ refresh, чуть выше
латентность; VRR-пользователям оставлять off (док larp). На поведение frame-cap не влияет.
**Привязка к билду:** нет. **Объём:** ~10-20 строк + тест парсинга.
**Вердикт: COMPLEMENTARY**, брать первым (самый дешёвый).

---

## 3. HDR10 отдельно: реалистичная оценка

### Как larp делает HDR (полная цепочка)

Главное: **тонмаппинг и HDR-рендер делает САМ тайтл**, слой только «разрешает» и презентует.
Никакого своего tonemap-пасса у larp нет.

1. **Разрешение тайтлу** — `larp-hle/src/modules/display.rs:61-76 try_enable_hdr`
   (XDisplay HDR provider, GUID `0x03f0fe74…`, метод vtable 0x20): если
   `larp_gpu::hdr::display_info()` даёт luminance — возвращает **1** и пишет в
   `XDisplayHdrModeInfo` три f32 `{minToneMapLuminance, maxToneMapLuminance,
   maxFullFrameToneMapLuminance}`; иначе **2** (SDR). Тайтл, получив 1, сам рендерит
   сцену в PQ/BT.2020 в 10-bit поверхность и презентует плоскость с color space 12.
2. **Запрос дисплея** — `larp-gpu/src/hdr.rs:72-134`: `CreateDXGIFactory1 → EnumAdapters1(0)
   → EnumOutputs(0) → IDXGIOutput6::GetDesc1` (EDID). Гейты: `LARP_HDR=1`
   (`hdr.rs:22-28`, trim-устойчивый парсер `hdr.rs:33-35`) и Windows HDR включён
   (`d.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`, `hdr.rs:101-107`) —
   иначе честный fallback в SDR с warn. `LARP_HDR_MAX_NITS` (200..10000) переопределяет
   max/maxFullFrame, сообщаемые тайтлу (`hdr.rs:108-131`); дефолты EDID с sanity-fallback
   (min 0.001, max 1000).
3. **Swap chain** — `hdr.rs:138-154 apply_swap_chain`: если HDR активен И back buffer
   `DXGI_FORMAT_R10G10B10A2_UNORM` → `SetColorSpace1(G2084_P2020)`, иначе `G22_P709` (SDR).
   Вызовы: при создании (`host.rs:17472`) и после каждого ResizeBuffers (`host.rs:17203`).
   Формат back buffer'а приходит от тайтла: `swap_format` маппит console-форматы 23..=25 →
   R10G10B10A2 (`host.rs:14420`). **DXGI HDR10 static metadata (`SetHDRMetaData`) larp НЕ
   шлёт** — только color space + EDID-luminance тайтлу.
4. **Две плоскости** — `queue.rs:828-840` (Plane 72 байта, `colour_space`,
   `HDR10_COLOUR_SPACE = 12`), `queue.rs:1155-1164 base_plane`: в HDR-режиме с отдельной
   UI-плоскостью тайтл даёт **UI первой (sRGB 8-bit), сцену второй (HDR10 10-bit)** —
   базой выбирается HDR-плоскость, иначе UI задал бы 8-bit формат и HDR не включился бы.
5. **Композиция UI поверх HDR** — `planes.rs:66-76` (шейдер): SDR UI →
   `pow(2.2)` → матрица BT.709→BT.2020 → `linear_to_pq(lin2020 * paper_white_nits)`;
   `LARP_HDR_PAPER_WHITE` 80..500 нит, дефолт 150 (`hdr.rs:59-70`). Флаги пасса:
   `2` = SDR-плоскость поверх PQ, `1` = PQ-сцена (exposure в PQ-домене) (`planes.rs:375-385`).
   F10-оверлей тоже красится в PQ (`overlay.rs:736-762,875-876`).

### Наше состояние (gap-лист)

| Блок | У нас | Что нужно |
|---|---|---|
| `try_enable_hdr` | `victory-hle/src/modules/display.rs:60-67` — заглушка, всегда 2; тест `sdr_and_display_deferrals:179-184` фиксирует 2 | Возврат 1 + `XDisplayHdrModeInfo` из EDID; обновить тест |
| HDR-модуль | Нет (`hdr.rs` отсутствует) | Порт `hdr.rs` (~154 строки): enabled/paper_white/display_info/apply_swap_chain |
| Формат 10-bit | **Уже есть**: `swap_format` `host.rs:15221` (23..=25 → R10G10B10A2) | Ничего |
| Color space | `SetColorSpace1` не вызывается нигде | Вызов при создании presenter (`host.rs:16162`) и после resize (`host.rs:15766`) |
| Выбор базовой плоскости | `queue.rs:951-1108 present` всегда берёт plane 0; `RetailPlane.color_space` (`queue.rs:675`) читается только для stride второй плоскости | `base_plane` по color space 12 (~30-40 строк, наш `overlay_resource:682-701` уже умеет читать 72-байтный stride) |
| Композиция | `compose.rs` blend в gamma-space, **формат back buffer при composite форсится в R8G8B8A8** (`host.rs:15694-15695`) — это блокирует HDR | HDR-ветка: 10-bit формат при PQ-базе; UI sRGB→BT.2020→PQ × paper_white; blend в линейном свете (~80-100 строк шейдера+констант) |
| Полосы FIT_BARS | Letterbox идёт через тот же composite (RGBA8) | HDR-aware выбор формата (иначе HDR+полосы = SDR) |
| Capture/replay | Readback ожидает BGRA8 (`display.rs:130-133` комментарий, capture.rs) | 10-bit readback или явный отказ HDR-кадров (диагностика, не блокер) |

### Зависит ли от билда?

**Смещений тайтла НЕ требует** — вся цепочка это HLE-интерфейс (XDisplay) + DXGI + композиция
наших же плоскостей. Единственная билд-зависимость: HDR-рендер самого тайтла должен работать
в нашем HLE-окружении. Билд тот же (1.0.2.1, §0), у larp на нём HDR работает — риск низкий,
 но не нулевой: наш статический патч `native_1440p.rs` целится в **SDR**-display-mode
(`SDR_MODE = 0x0615_c100`, `native_1440p.rs:28,47-50`) и RGBA8-scanout; комбинация
«HDR + native 1440p/ultrawide» потребует отдельной работы (HDR-mode структура и 10-bit
scanout-резервация). Первый этап — HDR только на дефолтном 4K-выходе.

### Объём: крупная фича или малая?

**Средне-крупная, отдельная веха.** Код: ~400-500 строк новых/изменённых (hdr.rs 154 +
display.rs ~20 + queue.rs ~40 + compose.rs ~100 + host.rs ~40 + тесты ~100). Это НЕ
«маленький флаг»:
- нужна реальная HDR-панель с включённым Windows HDR для проверки (EDID-ветки, fallback);
- высокая цена визуальной ошибки: неверный PQ/paper-white = выцветшая или тёмная картинка,
  неверный blend UI = серый HUD; обязательны скриншоты до/после и SDR-регрессия;
- взаимодействия: FIT_BARS (форс RGBA8), FSR FG/Streamline proxy (у larp HDR сосуществует
  с slfg, у нас не проверено), capture/replay, native-патчи;
- дефолт строго OFF (`VICTORY_HDR=0`), SDR-путь не меняется ни на байт.

Флаги: `VICTORY_HDR=0|1` (дефолт 0), `VICTORY_HDR_MAX_NITS=200..10000` (дефолт EDID),
`VICTORY_HDR_PAPER_WHITE=80..500` (дефолт 150). Имена/диапазоны/дефолты — как у larp
(проверенные значения).

**Вердикт: LARP-BETTER**, брать по запросу пользователя как отдельную задачу ПОСЛЕ дешёвых
фич; оценка 2-4 дня сфокусированной работы + аппаратная верификация.

---

## 4. Рекомендуемый порядок

Сначала дешёвые и не привязанные к билду/железу:

1. **`VICTORY_NO_TEARING`** (~10-20 строк, `host.rs presenter()`) — мгновенная польза при
   tear-полосах, нулевой риск для дефолтного пути. Бонусом отдельным коммитом —
   oversized-guard (стабильность DSC-мониторов).
2. **`VICTORY_SKIP_INTRO` / `VICTORY_SKIP_BINK`** (~420 строк порта + 10 строк подключения,
   `victory-hle/modules/bink.rs` + `run.rs:378,770`) — QoL на каждом старте, тесты larp
   переносятся целиком, билд-независимо.
3. **`VICTORY_DARK_TITLE`** (~120 строк, `victory-hle/modules/theme.rs` + `lifecycle.rs`) —
   косметика, нулевой риск, та же точка интеграции, что у larp.
4. **`VICTORY_EXPOSURE`** (~100-150 строк, `compose.rs` + `host.rs present_planes`) —
   реальная визуальная польза (яркость без настроек игры), не привязан к билду; требует
   single-plane composite-пасса (уже есть режим `single`) и линейного света для mul.
   Live-слайдер — вне scope (нет F10), env + лаунчер.
5. **`VICTORY_HUD_PLACEMENT` / `VICTORY_HUD_SCALE`** (~250-350 строк, `hud_layout.rs` +
   `draw.rs`) — experimental, только ultrawide; сначала капчура-верификация радарных
   сигнатур на нашем статическом native-пути, затем порт. Fail-safe: не совпало — не трогаем.
6. **HDR10 (`VICTORY_HDR`…)** — отдельная веха (§3), после всего выше или по явному запросу;
   нужно HDR-железо, SDR-регрессия обязательна.

Не брать: `LARP_STRETCH` (эквивалент `VICTORY_FIT_BARS=0`), F10-меню/live-инфраструктуру
(аудит §4 строка 648 — у нас нативный лаунчер), borderless-1px трюк (побочки с taskbar).

Общий флаг-дизайн: все новые `VICTORY_*` читаются один раз при старте (trim-устойчиво,
паттерн `hdr.rs:33-35`), дефолты сохраняют текущее поведение; в лаунчер — чекбоксы/поля
по паттерну `config.rs:1324-1326`; документировать в `docs/` по образцу
`larp-main/docs/environment-variables.md:54-61,72-73,97`.

---

## Приложение: ключевые файлы и строки

**larp-main (read-only):**
- `crates/larp-gpu/src/hdr.rs:22-28,59-70,72-134,138-154` — HDR-гейт, paper white, EDID, color space.
- `crates/larp-hle/src/modules/display.rs:61-76` — try_enable_hdr (1 + luminance / 2).
- `crates/larp-gpu/src/queue.rs:828-840,1155-1164` — Plane/colour_space 12, base_plane.
- `crates/larp-gpu/src/planes.rs:35-87,90-118,304-340,342-415` — exposure-шейдер, EV-атомик, aspect/stretch, пасс.
- `crates/larp-gpu/src/host.rs:17139-17141,17203,17390-17437,17472,18639-18641` — exposure-путь, resize color space, no_tearing/oversized, borderless composed.
- `crates/larp-hle/src/modules/bink.rs:51,86-96,122-155,173-212,237-268` — интро-сигнатура, обёртки, перемотка, SkipMovies.
- `crates/larp-hle/src/modules/theme.rs:13-29,43-93,95-110` + `lifecycle.rs:286,336-338` — dark title.
- `crates/larp-gpu/src/hud_layout.rs:50-110` + `draw.rs:6510-6559` — HUD viewport, радарные сигнатуры.
- `crates/larp-game/src/settings.rs:359-402` — F10 HUD/exposure; `larp-hle/src/settings.rs:352,1004-1017` — применение, legacy-4K UI flag.
- `crates/larp-loader/src/hooks.rs:6-7` — BUILD_1_0_2_1 (тот же билд).

**наше:**
- `crates/victory-hle/src/modules/display.rs:60-67,139-145,179-184` — SDR-заглушка + тест.
- `crates/victory-gpu/src/host.rs:15217-15225,15229-15251,15649-15902,16069-16194,16238-16284` — swap_format (10-bit уже есть), Presenter/tearing, present_planes/composite (форс RGBA8 при composite), presenter(), FIT_BARS.
- `crates/victory-gpu/src/compose.rs:14-40,42-60,100,200-280` — шейдер (gamma blend, single), fit_span, 4 root-constants, record.
- `crates/victory-gpu/src/queue.rs:660-701,951-1108` — Plane/RetailPlane/color_space, overlay_resource, present (base всегда plane 0).
- `crates/victory-gpu/src/draw.rs:6114-6168` + `streamline.rs:1871` — native_frontend_viewport (каркас для HUD-хука, те же хеши).
- `crates/victory-gpu/src/dxgi.rs:230-249` — VICTORY_DISPLAY_MODE.
- `crates/victory-loader/src/lib.rs:74-76`, `resolve.rs:31` — BUILD_1_0_2_1, ImportResolver.
- `apps/victory/src/run.rs:203-212,372-400,766-779` — ultrawide/native, цепочка резолверов (точки SkipMovies).
- `apps/victory/src/native_1440p.rs:25-73` — статические патчи SDR-выхода (byte-checked).
- `crates/victory-hle/src/modules/lifecycle.rs:324-336,503-562` — hook/window_proc (точки theme).
- `apps/victory-launcher/src/config.rs:1324-1326` — паттерн лаунчер-флага.
