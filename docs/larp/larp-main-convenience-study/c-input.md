# C — Геймплейный ввод: сравнительное изучение larp-main vs victory (ветка windows10)

Только анализ; исходники не менялись. Аудит `docs/larp-main-audit-report.md` §4 (строка 662)
отсеял этот блок как «игровые удобства, не оптимизации». Пользователь теперь хочет удобства —
здесь оценка, какие реально переносимы, с вердиктами и совместимостью с нашим билдом тайтла.

**Главный вывод (снимает «критический риск»):** мы и larp таргетим ОДИН И ТОТ ЖЕ билд —
`game_scarlett_master.exe` 1.0.2.1, BLAKE3 `b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93`.
Все offset'ы larp переносимы БЕЗ адаптации; каждый их хук защищён проверкой хеша/пролога и
при несовпадении молча отключается. Реальные блокеры — не билд, а (а) отсутствие у нас
инфраструктуры хуков `callhook`/`detour` и (б) объём кода. Подробности — §2.

Лицензии совместимы: оба проекта GPL-3.0-or-later (`Cargo.toml:11`); у larp-кода есть
атрибуции upstream (Darner/TrustNo1, VIscosity/FrancescoGelosoEterea, lobomfz/VIctory-xmem#273) —
при переносе сохранять их в шапках файлов.

---

## 1. Таблица вердиктов

Обозначения привязки к билду: **нет** — чистый HLE/layer; **.data** — чтение глобалов/структур
тайтла по offset'ам (без патча кода); **код** — хук кода тайтла (пролог/слот). Все offset'ы —
того же билда, что наш (см. §2), поэтому «переносима без адаптации билда» = да для всех,
кроме отмеченных инфраструктурных зависимостей.

| # | Фича (larp) | Вердикт | Привязка к билду | Переносима без адаптации? | Наш флаг (предлагаемый) | Объём (≈строк) |
|---|---|---|---|---|---|---|
| 1 | Direct 1:1 mouse camera (`mousehook.rs`, `LARP_MOUSE_CAMERA`, `LARP_MOUSE_CAMERA_SENS`) | **LARP-BETTER** | код: `look_pull` 0xE4E3D0 + .data HUD/паузы | да (нужен порт `callhook`) | `VICTORY_MOUSE_CAMERA=direct\|stick` | ~400 + callhook ~450 |
| 2 | Колесо мыши → cycle оружия/радио (`WHEEL_ACCUM`, `LARP_WHEEL_SENS`, `LARP_WHEEL_SCROLL_INVERT`) | **COMPLEMENTARY** | нет | да | `wheel 0\|1` в controls-файле | ~60 |
| 3 | Walk-клавиша (`LARP_WALK_KEY`, `LARP_WALK_SCALE`, `walk_stick`) | **COMPLEMENTARY** | нет | да | `walk <vk>`, `walk_scale <x>` | ~60 |
| 4 | Puzzle drag стиков (`left/right_stick_drag`, `LARP_STICK_DRAG_RANGE`) | **COMPLEMENTARY** | нет | да | `left_stick_drag`/`right_stick_drag`, `stick_drag_range` | ~150 |
| 5 | `right_stick_mouse` (Alt-удержание для 360° стика при direct-камере) | **COMPLEMENTARY** | нет (парный к #1) | да, после #1 | `right_stick_mouse <vk>` | ~60 |
| 6 | Сохранение коротких тапов (`taps.rs`) | **COMPLEMENTARY** | нет | да | без флага (всегда) | ~80 |
| 7 | First person (`firstperson.rs`, `LARP_FIRST_PERSON`, F7) | **COMPLEMENTARY** | код: селектор 0x8317A0 + аксессор 0x5073C20 | да (нужен `callhook`) | `VICTORY_FIRST_PERSON=1` + F7 | ~150 |
| 8 | Keyboard driving (`vehicle.rs` + `LARP_KEYBOARD_DRIVING`) | **LARP-BETTER** (KBM) | .data: ECS/seat (~12 глобалов) | да | `VICTORY_KEYBOARD_DRIVING=1` | ~1100 (с seat) |
| 9 | Vehicle auto-center on/auto/off (`LARP_VEHICLE_AUTO_CENTER`, F8) | **COMPLEMENTARY** | код: call-site 0x7C5EE1 → 0xB69900 | да (нужен `callhook`) | `VICTORY_VEHICLE_AUTO_CENTER=on\|auto\|off` | входит в #8 |
| 10 | Flight-клавиши + `LARP_FLIGHT_MOUSE` | **COMPLEMENTARY** | .data: seat `AircraftPilot` | да, после #8 | `flight_*` в controls-файле, `VICTORY_FLIGHT_MOUSE=1` | ~400 |
| 11 | `LARP_LMB_MELEE` (ЛКМ = удар без оружия) | **COMPLEMENTARY** | .data: weapon-компонент 0x4B | да, после #8 | `VICTORY_LMB_MELEE=1` | ~40 + weapon-read |
| 12 | `LARP_ADS_SENS` (чувствительность при прицеливании) | **COMPLEMENTARY** | .data: weapon-read + on-foot | да, после #8 | `VICTORY_ADS_SENS=<0.1..2.0>` | ~50 |
| 13 | Map mouse (`mapmouse.rs`, `LARP_MAP_MOUSE=full\|wheel\|0`, `LARP_MAP_DRAG_SENS`, `LARP_MAP_WHEEL_INVERT`) | **LARP-BETTER**, самый тяжёлый | код: ~15 хук-сайтов карты | да (нужен `callhook`), высокая сложность | `VICTORY_MAP_MOUSE=full\|wheel\|0` | ~1300 |
| 14 | DualSense adaptive triggers + lightbar (`playstation.rs` effects-часть, `ps5_trigger.rs`, `LARP_DS_TRIGGERS/_STRENGTH/_LIGHTBAR/_TRIGGER_RUMBLE`) | **LARP-BETTER** | код: слот 0x65F1CF0 → apply 0xC16250 (подмена указателя, не патч кода) | да | `VICTORY_DS_TRIGGERS=auto\|0\|1`, `VICTORY_DS_TRIGGER_STRENGTH`, `VICTORY_DS_LIGHTBAR` | ~1800 (дельта к нашему hid.rs) |
| 15 | R2 vehicle notch (`larp-loader/vehicle_notch.rs`) | **COMPLEMENTARY** | код: продюсер 0xD1B510, гейт 0xD1BAB0, .data 0x4DD7540 | да | часть `VICTORY_DS_TRIGGERS` | ~300 |
| 16 | PS5 rumble curve (`larp-loader/ps5_rumble.rs`) | **COMPLEMENTARY** | код: слот эмиттера 0x6194E18 | да | часть `VICTORY_DS_TRIGGERS` | ~150 |
| 17 | DualSense haptics через WASAPI (`haptics.rs`, `LARP_DS_HAPTICS`, `LARP_HAPTICS_GAIN_DB`) | **COMPLEMENTARY** (уникально, у нас нет) | код: микшер 0x4E59960 (свой трамплин, callhook не нужен) + .data 0xA924088 | да | `VICTORY_DS_HAPTICS=auto\|0\|1`, `VICTORY_HAPTICS_GAIN_DB` | ~950 |
| 18 | Touchpad-жесты (`touchpad.rs`, `LARP_DS_TOUCHPAD=on\|map\|split\|0`) | **COMPLEMENTARY** | нет для свайпов; map-часть зависит от #13 | да (свайпы сразу) | `VICTORY_DS_TOUCHPAD` | ~400 (свайпы) / ~850 (целиком) |
| 19 | Button prompts PS/клавиши (`LARP_PROMPTS`, `larp-game/prompts/*`, `larp-formats/gfx.rs`) | **COMPLEMENTARY**, дорого | код: слот 0x62F3388 + `string_assign` 0xEB_BA60 | да, но нужен порт `gfx.rs` в victory-formats | `VICTORY_PROMPTS=auto\|keys\|playstation\|xbox` | ~4300 (вкл. gfx ~900) |
| 20 | SDL3-бэкенд падов (`sdl.rs`, `LARP_SDL_PATH`) | **SKIP** | нет | да, но внешняя `SDL3.dll` | — | ~600 |
| 21 | Скриптовый ввод (`script.rs`, `LARP_INPUT_SCRIPT`) | **EQUIVALENT / OURS-BETTER** | нет | — (у нас богаче) | — | — |
| 22 | Input-статистика (`stats.rs`) | **SKIP** (диагностика, не удобство) | нет | — | — | ~700 |
| 23 | Stick-эмуляция мыши (`smooth_mouse_stick`) | **EQUIVALENT** | нет | — (наш `mouse_stick` аналогичен) | — | — |
| 24 | `rainrange.rs` | **ВНЕ БЛОКА ВВОДА** (графика: sync дождя) | код: render-phases | отложить в графический трек | — | ~100 + phase-хуки |
| 25 | `spatial_fallback.rs` | **ВНЕ БЛОКА ВВОДА** (аудио: тихие устройства/роутеры) | код: detour 0x1E7F580 | да, но нужен порт `detour.rs` (~600 строк) | `VICTORY_SPATIAL_FALLBACK` | ~700 + detour |
| 26 | `controls.ini` профили (Classic PC и т.п.), F10-меню, rebind-UI | **SKIP** | нет | — (у нас свой лаунчер + `VICTORY_CONTROLS_FILE`) | — | — |

У нас УЖЕ есть (не предлагать повторно): Raw Input клавиатура (`VICTORY_RAW_KEYS`),
клавиатура-stand-in геймпад (`FALLBACK_BUTTONS`/`FUNCTIONS`), мышь→правый стик
(`VICTORY_CONTROLS_FILE`: mouse/sensitivity/invert_y/deadzone/curve/full_at),
захват/скрытие курсора (`mouse_look_active`, `lifecycle.rs`), DualSense/DS4/Edge raw HID
с классической вибрацией (`gameinput/hid.rs`), record/replay ввода (`VICTORY_INPUT_RECORD/REPLAY`),
скриптовые клавиши (`VICTORY_KEYS*`).

---

## 2. Совместимость с нашим билдом тайтла

### 2.1. Какой билд таргетим мы

* `crates/victory-loader/src/lib.rs:74-76` — `BUILD_1_0_2_1 = "b99f876b74d4a77f"`;
  `lib.rs:114` — полный хеш `b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93`.
* `crates/victory-loader/src/frame_rate.rs:5` и `resolution.rs:7` — прямо сказано:
  «game_scarlett_master.exe 1.0.2.1, image offsets».
* `apps/victory/src/native_1440p.rs:25` — `RETAIL_BUILD` = тот же полный хеш.
* Наши патчи уже используют offset'ы этого билда: frame_rate `SITES`
  (0x1E0FC62, 0x224359A, 0x2241FDB; `FRAME_US` 0x98F84AC, `LIMITER_ON` 0x7453EC9,
  `TIMERS` `frame_rate.rs:151`), resolution `apply_asked`, watchdog
  (`WATCHDOG_QUIT` 0x71B6340 / `WATCHDOG_TRAP` 0x23CF683, `lib.rs:82-90`),
  `write_sites` (динамические сайты из `victory-gpu/titlewrite`).

### 2.2. Какой билд таргетит larp

* `larp-main/crates/larp-game/src/lib.rs:24-31` — единственный `KNOWN_BUILDS`:
  label «Xbox Series master», blake3 `b99f876b74d4a77f…` — **байт в байт наш**.
* `larp-game/src/hooks.rs:1384` — таблица хуков только для этого хеша;
  `larp-hle/src/vehicle.rs:36,207` — гейт по префиксу `b99f876b74d4a77f`.
* Перекрёстная проверка: `ENGINE_TIME_MS = 0x0ABB_EF40` (`mousehook.rs:34`) — это наш
  `frame_rate::TIMERS[2] = 0xabbef40` (`frame_rate.rs:151`). Раскладка образа совпадает.

**Следствие:** формулировка аудита «перенос потребует хуков тайтла, специфичных для их билда
1.0.2.1» фактически неверна в части риска — билд наш. Offset'ы переносятся напрямую.
`victory-game/src/lib.rs:18` (`KNOWN_BUILDS` пуст) стоит заполнить этим хешем и складывать
таблицы offset'ов туда — это штатное место по архитектуре (`lib.rs:1-4`) и по
`docs/asset-policy.md:20-23` (разрешены build identities, per-build offsets и byte-pattern
signatures; прологи larp по 5–17 байт — именно такие сигнатуры).

### 2.3. Что реально нужно для переноса (инфраструктура)

1. **`callhook` (у нас НЕТ).** `larp-loader/src/callhook.rs` (~450 строк): entry-hook
   (`hook_entry`), call-site redirect (`redirect_call`), after-return stub (`after_stub`),
   структура `Regs` (:35-45), position-independent танки (:62-95), страница кода в пределах
   rel32 через `crate::tls::near` (:98-102). У нас есть предпосылки:
   `victory-loader/src/tls.rs:143` — приватный `fn near(base, size)` (сделать доступным),
   `console_insn::jump`, `write_sites` уже генерирует стабы и проверяет ожидаемые байты.
   Порт callhook — отдельная маленькая задача, не меняет поведение до установки хуков.
2. **`detour` (у нас НЕТ).** `larp-loader/src/detour.rs` (~600 строк) — нужен только
   `spatial_fallback` (аудио-трек) и, возможно, prompts. Для ввода достаточно callhook.
3. **Окно установки.** Все хуки ставятся после маппинга образа, ДО старта потоков тайтла.
   У нас оно есть: `apps/victory/src/run.rs` — `hash` (:193), `set_main_image` (:301),
   `write_sites::apply_asked` (:404), `frame_rate::apply` (:411-418),
   `resolution::apply_asked` (:435), затем `spawn_main`. Новые install-вызовы — сюда же.
   `prepare()` правит только заголовки/импорты/TLS, байты кода в хук-сайтах не трогает —
   пролог-проверки останутся валидны.
4. **Защита от чужого билда уже встроена в larp-код:** каждый install сверяет пролог/слот
   (`mousehook.rs:344-351`, `haptics.rs:462-473`, `playstation.rs:595-604`,
   `vehicle.rs:207-212`, mapmouse — каждый сайт) и при несовпадении пишет warn и отключает
   фичу. Это и есть наш флаг отката на уровне билда; дополнительно для каждой фичи предлагается env-флаг.
5. **`victory-formats/gfx.rs` (у нас НЕТ)** — парсер/переписыватель Scaleform GFx-муви
   (`larp-formats/src/gfx.rs`, 35.5 KB) нужен только для prompts (#19).

### 2.4. Какие фичи требуют чужих offset'ов

Ни одна — все offset'ы нашего билда. Но по степени связности с образом:

* **Без привязки к образу вообще:** колесо, walk, drag, taps, touchpad-свайпы, SDL, script.
* **Только чтение .data (без патча кода):** seat/weapon/cinematic из `vehicle.rs`
  (ECS-глобалы 0xABBEECC/0xABBEED8/0xABBEEE8/0xABBF3B0, LOCAL_PLAYER 0xAB56E38 и др.),
  HUD-глобалы mousehook (0x9848C01, 0xABBE2E0/E1, 0x7446278, 0x999ABD8).
  Риск ниже: указатели проверяются (`ptr_ok`), при мусоре — graceful `None`.
* **Патч кода/слотов (самые чувствительные):** mousehook (1 сайт), vehicle auto-center
  (1 call-site), mapmouse (~15 сайтов), haptics (1 сайт + трамплин), DS triggers
  (подмена указателя в .data-слоте), vehicle_notch, ps5_rumble, prompts, firstperson.
  Все с пролог/слот-гардами. На другом билде просто не включатся.

---

## 3. Пофичный разбор переносимого

### 3.1. Direct 1:1 mouse camera — LARP-BETTER, приоритет №1 среди build-зависимых

**Механизм larp** (`larp-hle/src/mousehook.rs`, 393 строки):
* Хук `look_pull` (RVA `0xE4E3D0`, пролог `41 57 41 56 56 57 55 53`, :31-32) — единственный
  потребитель, заполняющий `LookInputBlock` радианными дельтами `(dHeading, dPitch)` для обеих
  камер взгляда тайтла. Entry-хук подменяет адрес возврата на `after_stub` (:190-199);
  по возврату (:201-249) сырое движение мыши (counts из `WM_INPUT`, `add_motion` :148)
  умножается на `CAMERA_SENS` (дефолт 0.0015 рад/count, `LARP_MOUSE_CAMERA_SENS` :86-92)
  и на зум тайтла `[block+0x30]/[block+0x34]` (валидация 0.02..2.0) и прибавляется к
  `[block+0x00]` (heading) / `[block+0x04]` (pitch); поля «looked lately» +0x8C/+0x90/+0x94
  помечаются как после движения стика (время из `ENGINE_TIME_MS` 0xABBEF40).
* Автоматический откат на правый стик (:164-170 `camera_live`): мышь не захвачена; открыт
  weapon/radio wheel (кэш HUD-таблицы: `UI_HUD_MGR` 0x999ABD8, бинарный поиск по joaat
  `hud_quick_select` 0x2C790E9C, vtbl-проверка `HUD_STD_STATE_VFN` 0x4DF8430, :253-333);
  тайтл не запрашивал камеру >100 мс (меню/карта); удержан `right_stick_mouse` (Alt).
  Движение, накопленное вне игры, сбрасывается (`clear_motion`), чтобы вид не прыгал.
* Второй камере, запросившей в пределах 1.5 мс, выдаётся то же движение (BLEND_LATCH :175-188).
* Установка только при совпадении пролога (:340-373); дефолт ON при MnK, opt-out
  `LARP_MOUSE_CAMERA=stick|0|off`.

**Наш эквивалент:** только эмуляция правого стика (`gameinput.rs:494-508 mouse_stick`:
скорость→дедзона 0.2→curve→full_at 1200 counts/s). Это принципиально хуже 1:1: нелинейность,
мёртвая зона, потолок скорости, сглаживание ~25 мс. Direct-камеры у нас нет.

**Дизайн интеграции:**
* Порт `callhook` в `crates/victory-loader/src/callhook.rs` (использовать наш `tls::near`).
* Новый `crates/victory-hle/src/mousehook.rs` (по образцу larp, имена наши); offset'ы —
  в `crates/victory-game/src/hooks.rs` (новая таблица для хеша b99f876b…).
* `lifecycle.rs:449 raw_mouse` → дополнительно `mousehook::add_motion(dx, dy)`.
* `gameinput.rs`: в `fallback_with`/poll обнулять вклад мыши в правый стик, когда
  `mousehook::camera_live()`; sens/invert_y брать из нашего `Controls`.
* Флаг: `VICTORY_MOUSE_CAMERA=direct|stick` (дефолт `stick` — сначала opt-in, после
  обкатки можно сделать direct дефолтом при активном controls-файле, как у larp).
  `VICTORY_MOUSE_CAMERA_SENS` (0.00005..0.05). Откат: `stick`/несовпадение пролога.

**Риски:** запись в живой `LookInputBlock` на потоке камеры тайтла (все указатели проверяются,
`catch_unwind`); кэш HUD-таблицы может устареть на 50 мс (у larp это осознанный компромисс);
зум-масштаб читается из блока — на нестандартных камерах (катсцены) возможен двойной учёт,
но larp гасит это проверками frontend/pause. Объём: ~400 строк + callhook ~450.

### 3.2. First person — COMPLEMENTARY, дёшево

**Механизм larp:** `firstperson.rs` (75 строк): на входе селектора камеры тайтла
(`hooks.rs:2100-2105`: `select` RVA `0x8317A0`, пролог `41 57 41 56 56 57 53`; аксессор
`view_state` `0x5073C20`, режим — u32 по `+0x98`) держит view mode = 2, пока опция включена;
при выключении возвращает сохранённое значение (:37-52). Хук ставит `apps/larp/src/hooks.rs:2453-2467`
(`FIRST_PERSON_MODE_AT`). Переключение F7 / строка меню. Работает пешком и в машине
(проверено 2026-12-04, `hooks.rs:2109-2114`).

**Наш эквивалент:** нет.

**Интеграция:** entry-hook через callhook (before-only, after не нужен);
`crates/victory-hle/src/firstperson.rs` + таблица в victory-game; F7 — в нашем
keyboard-пути (`gameinput.rs`/`lifecycle.rs`). Флаг `VICTORY_FIRST_PERSON=1` (дефолт 0).
**Риски:** FOV остаётся тайтловским (их issue #490 — не регулируется); короткая чёрная
врезка при переключении (штатное поведение тайтла). Откат: флаг/пролог. ~150 строк.

### 3.3. Vehicle: keyboard driving + auto-center + flight — LARP-BETTER/COMPLEMENTARY

**Механизм larp** (`vehicle.rs`, ~870 строк + применения в `mouse.rs`):
* `seat()` (:361-394) — чистое чтение .data: `LOCAL_PLAYER` 0xAB56E38 → ped handle (+0x9C) →
  ECS-компоненты (`PED_COMP_STRIDE/MAP/POOLS` 0xABBEECC/D8/E8, компоненты 0x46/0x47 —
  транспорт, 0x4B — оружие) → `is_driver_of` (:615) через реестр компонентов
  `GLOBAL_COMP_REGISTRY` 0xABBF3B0 (страйд 0x238, слот сиденья +0x77) → `is_aircraft` (:634)
  по model info (+0x20 → +0x99&7==5, тип +0x1DC: 1 самолёт, 5 вертолёт, 6 дирижабль).
  Все указатели через `ptr_ok`, границы пулов проверяются. Возврат `Seat::None` вне игры
  (`in_play` :345 — frontend/pause-флаги + карта).
* **Keyboard driving** (`LARP_KEYBOARD_DRIVING`, применяется в `mouse.rs:3347-3358
  apply_driving_overrides`): за рулём W/S → правый/левый триггер (газ/тормоз), A/D — руль,
  Shift/Ctrl — наклоны (левый стик), ЛКМ/ПКМ → RB/LB; учитывается cinematic-камера
  (:412-447, директор-глобалы 0x99FECE8/0x98C1470/0x98C1478/0x98C14E8, render state +0x258).
* **Auto-center** (`LARP_VEHICLE_AUTO_CENTER=on|auto|off`, F8-цикл :139-162):
  `redirect_call` на call-site `0x7C5EE1` (вызов `0xB69900`), after-stub (:274-284)
  удерживает heading/pitch и гасит пружины (:308-342: выходы +0xE8/+0xF0, пружины
  +0x48/0x64/0x80/0x9C, +0x178). `auto` — 1.5 с свободы после движения мыши (:62, :118-126).
* **Flight** (`flight_*`-биндинги, `LARP_FLIGHT_MOUSE`): в кресле пилота WASD/нумпад —
  тангаж/крен/рыскание, W/S — тяга/коллектив; мышь летает вместо камеры
  (`mouse.rs:3300, 3423-3427`). Зависит от `seat()==AircraftPilot`.
* **Weapon-read** (:655-697): хеш оружия из компонента 0x4B (+0x1714), `WEAPON_UNARMED`
  0xA2719263 → `is_unarmed()` для LMB melee и ADS.

**Наш эквивалент:** нет ничего vehicle-aware; наш stand-in всегда «пешеходный»
(`FUNCTIONS`: W/A/S/D — левый стик, LMB — RT и т.д.).

**Интеграция:** `crates/victory-hle/src/vehicle.rs` (seat/weapon/cinematic — чтение .data;
auto-center — callhook) + применения в нашем `fallback_with`/`Controls`. Флаги:
`VICTORY_KEYBOARD_DRIVING=1` (дефолт 0), `VICTORY_VEHICLE_AUTO_CENTER=on|auto|off`
(дефолт on = поведение тайтла), `VICTORY_FLIGHT_MOUSE=1`, `flight_*`-строки в controls-файле.
Гейт по хешу билда обязателен (как `vehicle.rs:207`).
**Риски:** ECS-раскладка — самая «глубокая» привязка к билду (многоуровневые указатели);
все чтения защищены, но на другом билде фича должна отключаться целиком. Запись в пружины
камеры — только когда игрок в транспорте и bypass запрошен. Откат: флаги/хеш/пролог call-site.
Объём: seat+driving+auto-center ~1100 строк, flight ~400, weapon-read ~100.

### 3.4. LMB melee и ADS sens — COMPLEMENTARY, маленькие надстройки над #3.3

* `LARP_LMB_MELEE` (`mouse.rs:2053-2057`): пешком, без оружия, вне wheel — ЛКМ дополнительно
  жмёт X (удар). При неизвестном оружии — ничего (чтобы не было случайных ударов).
* `LARP_ADS_SENS` (`mouse.rs:2024-2042`, `ARMED_AIMING` :3399-3402): пешком, с оружием,
  LT>0.5, вне wheel → множитель чувствительности (0.1..2.0) для stick- и direct-камеры.
* Оба требуют weapon-read (#3.3). Флаги `VICTORY_LMB_MELEE=1` (дефолт 0),
  `VICTORY_ADS_SENS=<x>` (дефолт 1.0). Объём ~90 строк поверх weapon-read.

### 3.5. Map mouse — LARP-BETTER, но самый тяжёлый; брать поздним этапом

**Механизм larp** (`mapmouse.rs`, ~1140 строк): ~15 хук-сайтов (константы :56-89):
update/bind/unbind/dtor `MapInputHandler` (0x2322EA0/0x2323DF0/0x2322A20/0x2322DC0,
vtable 0x61BAE50, менеджер 0x74FC260), вызов получения `MapCam` (0x2322EC3→0x2324020),
центрирование курсора (0x2323392), хелперы пан/зум/интерьер (0x22DAAC0/0x22DAF20/0x22DA8C0/
0x22DA980/0x22C9BE0/0x23246D0/0x2324060/0x23240C0/0x2324120/0x22DDFC0). Каждый — со своим
прологом. Пока карта открыта, мышь отпускается (захват возвращается при закрытии):
клик = A (вейпоинт), драг = пан 1:1 (`LARP_MAP_DRAG_SENS` 2.5), колесо = зум вокруг курсора,
ПКМ = B (назад), СКМ = X; режим `wheel` — мышь не отпускается, зум только колесом.
Клики превращаются в короткие импульсы пада (`MapPad` :44-52, импульс 60–150 мс :99-101).

**Наш эквивалент:** нет; на карте наш захват мыши продолжает крутить камеру/стик.

**Интеграция:** отдельный `crates/victory-hle/src/mapmouse.rs` + handoff захвата в
`lifecycle.rs`/`gameinput.rs` (у larp это `MAP_RELEASED`/`MAP_OPEN_HINT` в mouse.rs).
Флаг `VICTORY_MAP_MOUSE=full|wheel|0` (дефолт full при активном MnK, как у larp).
**Риски:** максимальная плотность хуков на один экран UI; все гарды на месте, но отлаживать
дорого. Рекомендуется после #1/#3 и только при спросе на карту. ~1300 строк.

### 3.6. Чистые HLE-удобства (без привязки к билду) — брать первыми

Всё в `larp-hle/src/modules/gameinput/mouse.rs`, у нас интегрируется в
`gameinput.rs` (`Controls`/`fallback_with`) и `lifecycle.rs`:

1. **Колесо → оружие/радио** (:3330-3335): `WHEEL_ACCUM` из `WM_MOUSEWHEEL`, знак → LEFT/RIGHT
   (D-pad) на один poll; `LARP_WHEEL_SENS`/`LARP_WHEEL_SCROLL_INVERT`. У нас колеса нет вообще
   (в `lifecycle.rs` только `WM_INPUT` движение). Добавить обработку `WM_MOUSEWHEEL` в
   `lifecycle.rs:510`-диспетчер и аккумулятор в `gameinput.rs`. ~60 строк. Дефолт: вкл при
   активном controls-файле; откат `wheel 0`.
2. **Walk** (:827-833, :2060-2066, :3443-3447): удержание клавиши укорачивает левый стик до
   `walk_scale` (дефолт 0.4) с сохранением направления. Строки `walk <vk>`, `walk_scale <x>`
   в наш controls-файл + `VICTORY_WALK_KEY`/`VICTORY_WALK_SCALE`. ~60 строк. Дефолт: не привязано.
3. **Puzzle drag** (:3311-3315, `advance_drag`, `drag_range` :3110): удержание
   `left_stick_drag`/`right_stick_drag` (дефолт MOUSE4/MOUSE5 в их профиле) — мышь ставит
   соответствующий стик и он остаётся где отпущен; `LARP_STICK_DRAG_RANGE` (50..5000, дефолт
   400 counts до полного стика). Нужно для мини-игр (взлом/рыбалка/угон). ~150 строк.
4. **`right_stick_mouse`** (:3302-3310): Alt-удержание при direct-камере временно возвращает
   мышь на аналоговый правый стик (360°). Парный к #1, ~60 строк.
5. **taps.rs** (2.9 KB): короткий тап (нажатие+отпускание между 8-мс poll'ами) сохраняется
   до следующего чтения тайтла; не переигрывается после длинного стопа. У нас poll тоже 8 мс
   (`gameinput.rs:67`) и тап может потеряться. ~80 строк, без флага.

**Риски:** минимальные, всё в нашем слое; откат — строки controls-файла/env.

### 3.7. DualSense: adaptive triggers, lightbar, R2 notch, PS5 rumble — LARP-BETTER

**Наш эквивалент:** `gameinput/hid.rs` читает DS4/DualSense/Edge (USB/BT, донгл 0x0BA0)
 и шлёт классическую вибрацию (`rumble` :202, моторы + CRC). Adaptive triggers, lightbar,
эффекты тайтла — НЕТ (тачпад-клик → VIEW, :129).

**Механизм larp:**
* `playstation.rs:501-645 install_hook`: в .data-слоте `0x65F1CF0` (vtable slot 22) тайтл
  держит указатель на свой pad-apply `0xC16250`. Слот сверяется (`read_volatile == original`),
  `VirtualProtect` → подмена на `apply_hook` (:651) → защита обратно. `apply_hook` вызывает
  оригинал, затем разбирает список эффектов, которые тайтл САМ строит (Xbox-билд тоже их
  строит — PS5-обработчик просто не подключён): триггерные эффекты (объекты +0x10) →
  11-байтовые payload'ы DualSense (`Trigger=[u8;11]` :81; режимы 0x21 Feedback / 0x25 Weapon /
  0x26 Vibration), lightbar (target 4, type 1 цвет / type 2 дефолт `[0,0,0x40]` :511-568).
  Граница образа `IMAGE_MAX` 0xB06C200 (:509) для валидации указателей.
* `ps5_trigger.rs`: `Intensity` Strong/Medium/Weak/Off (:11-57) и `scale_encoded` (:66-94) —
  масштабирует зоны 1..8, не обнуляя активные; Off → чистый релиз `[0;11]`.
  `LARP_DS_TRIGGER_STRENGTH`, тест-режимы `LARP_DS_TRIGGERS=2|3`.
* `larp-loader/vehicle_notch.rs`: R2-«ступенька» газа в транспорте, порт PS5-логики:
  продюсер `0x140D1B510`, гейт `0x140D1BAB0`, `PLAYER_VEHICLE` 0x4DD7540, класс ≠ 8,
  компоненты 12/17; обёртка вызова продюсера (:237-248).
* `larp-loader/ps5_rumble.rs`: подмена записи таблицы эмиттеров `0x6194E18`: single-strength
  эмиттер Xbox `0x41C5E30` заменяется PS5-кривой деления (:45-60) и передаёт результат
  двухмоторному эмиттеру `0xC16170` (таблица `0x65B4C68`). Активируется только при
  подключённом PS-паде (`set_active`), Xbox-пады не трогает.
* Активация/деактивация по подключению пада (`sync_active_hooks`), релиз триггеров и остановка
  вибрации при выходе (`gameinput.rs:138 shutdown` + ConsoleCtrlHandler :148).
* Пресеты тайтла (`title_presets` :92-108) — 10-зоные кривые и цвета lightbar из настроек
  PS5-версии; это маленькие interoperability-константы (asset-policy их допускает, но при
  переносе оформить как наши именованные константы).

**Интеграция:** расширить `gameinput/hid.rs` (или новый `gameinput/ds_effects.rs`) отправкой
output-репортов с триггерами/lightbar (формат уже знаем по rumble); подмена слота — в
`crates/victory-hle/src/modules/gameinput/playstation.rs`-аналоге, offset'ы в victory-game;
notch/rumble — в victory-loader (как у larp). Флаги: `VICTORY_DS_TRIGGERS=auto|0|1|2|3`
(дефолт auto = вкл при PS-паде), `VICTORY_DS_TRIGGER_STRENGTH=strong|medium|weak|off`,
`VICTORY_DS_LIGHTBAR=<rgb>|off|dynamic`. Обязательно: релиз при выходе/краше (иначе триггер
остаётся «залипшим» физически).
**Риски:** запись в .data-слот тайтла (гард по значению); раскладка effect-объектов (+0x10);
подключение/отключение пада на лету. Откат: `VICTORY_DS_TRIGGERS=0`, несовпадение слота.
Объём: дельта ~1800 строк (чтение HID у нас уже есть) + notch ~300 + rumble ~150.

### 3.8. DualSense haptics (WASAPI) — COMPLEMENTARY, уникальная фича

**Механизм larp** (`haptics.rs`, ~950 строк): звуки для актуаторов пада идут в микс-группу
`PadHaptics` (effect route 7); Xbox-билд создаёт группу, но никуда её не выводит.
Хук перед per-group output step микшера (`0x4E59960`, пролог 17 байт :41-44, свой трамплин
без callhook: копия пролога + jmp обратно, :474-524) копирует 2 канала × 256 float/кадр
в ring (~85 мс); наш поток играет ring через WASAPI shared на channels 3-4 USB-аудио
endpoint'а «Speakers (DualSense Wireless Controller)» (каналы 1-2 — динамик пада — молчат).
Группа находится через менеджер `0xA924088` и индекс `PadHaptics` `0xAA36944`
(поля группы: буферы +0x670, каналы +0x7D0, output +0x7B0, sends +0x7CC).
Gain дефолт +8 dB (тайтловые +14/+20 клиппят; `LARP_HAPTICS_GAIN_DB`), лог `LARP_HAPTICS_LOG`.
Standby до подключения PS-паду; `LARP_DS_HAPTICS=0` — выкл.

**Наш эквивалент:** нет (вибрация моторами — другое).

**Интеграция:** новый `crates/victory-hle/src/modules/gameinput/haptics.rs`; хук ставится в
run.rs до старта тайтла; WASAPI-плеер — наш (у нас уже есть audio-модуль с WASAPI-опытом).
Флаги `VICTORY_DS_HAPTICS=auto|0|1`, `VICTORY_HAPTICS_GAIN_DB`.
**Риски:** нужен USB-аудио endpoint DualSense (BT-аудио у Windows нет — только USB);
горячий путь потока микшера (только memcpy 2 КБ/кадр); трамплин копирует 17 байт пролога —
позиционно-независимые, проверено larp. Откат: флаг/пролог. ~950 строк.

### 3.9. Touchpad-жесты — COMPLEMENTARY

**Механизм larp** (`touchpad.rs`, ~850 строк): декод ёмкостных точек по раскладкам
Linux `hid-playstation.c` (DS USB 0x01 байты 33..41, BT 0x31 34..42; DS4 USB count@33,
BT count@35). Режимы `LARP_DS_TOUCHPAD=0|map|on|split`: свайпы 4 направлений → импульсы
D-pad 80 мс (:32, пороги :47-51 — защита от случайных касаний у стиков); map — пан/пинч
(требует mapmouse); split — клик правой половины = MENU, левой = VIEW.

**Наш эквивалент:** только тачпад-клик → VIEW (`hid.rs:129`).

**Интеграция:** декодер + свайпы в наш `hid.rs`/новый `gameinput/touchpad.rs` — БЕЗ
привязки к билду; map-жесты позже с #3.5. Флаг `VICTORY_DS_TOUCHPAD=on|map|split|0`
(дефолт on, как у larp). Риски: ложные свайпы (пороги уже подобраны larp). ~400 строк (свайпы).

### 3.10. Prompts (PS-символы / клавиатурные кейкапы) — COMPLEMENTARY, дорого

**Механизм larp:** `larp-game/prompts/hook.rs:175-199`: подмена указателя
`movie_address_builder` (слот `0x62F3388`) + detour `string_assign` (`0xEB_BA60`), чтобы
узнать имя icon-муви; при выдаче муви стриминг-стором (kind 0) икон-муви (28 КБ)
перерисовывается в PS-символы или кейкапы привязанных клавиш (`prompts.rs`,
`prompts/playstation.rs` 58 KB, `prompts/font.rs` 12.7 KB) и подменяется адресом копии.
Стиль выбирается один раз на старте (`apps/larp/src/run.rs:143-178, 728`): mnk → keys,
PS-пад → playstation, иначе xbox. Нужен `larp-formats/gfx.rs` (35.5 KB) — парсер/райтер GFx.

**Наш эквивалент:** нет; у нас стоковые Xbox-подсказки.

**Интеграция:** порт `gfx.rs` → `crates/victory-formats/src/gfx.rs`; хук →
`crates/victory-game/src/prompts/` (таблица offset'ов уже в их `KnownBuild.key_prompts`);
стиль — `VICTORY_PROMPTS=auto|keys|playstation|xbox` (дефолт auto). Кейкапы рисуются
процедурно из наших биндингов (ассеты тайтла не копируются — asset-policy соблюдён).
**Риски:** самый большой не-вводный кусок (gfx + шрифты + отрисовка); хук на потоке загрузки
UI; при несовпадении слота — graceful refusal (`Refusal`). Откат: `VICTORY_PROMPTS=xbox`.
Объём ~4300 строк. Брать только после всего остального ввода, если пользователь хочет.

### 3.11. SKIP-позиции

* **sdl.rs** — альтернативный хост-бэкенд через SDL3.dll (`LARP_SDL_PATH`): покрывает пады,
  которые не видит XInput (Switch Pro и т.п.). У нас XInput + Sony raw HID уже есть;
  внешняя DLL — против нашего пути деплоя. SKIP (вернуться, если появится спрос на
  не-Sony не-XInput пады; тогда лучше расширить наш HID-путь, а не тащить SDL).
* **script.rs** (`LARP_INPUT_SCRIPT`) — у нас `VICTORY_INPUT_RECORD/REPLAY` (padtape,
  `gameinput.rs:101-108`) + `VICTORY_KEYS/KEYS_FILE/KEYS_UNTIL` богаче (запись+воспроизведение,
  wait-гейты). EQUIVALENT/OURS-BETTER.
* **stats.rs** — диагностика латентности ввода; не удобство. У нас есть victory-tracy.
  SKIP (можно взять позже как диагностику).
* **controls.ini-профили/F10/rebind-UI** — у нас свой Win32-лаунчер и
  `VICTORY_CONTROLS_FILE`; перенос их меню противоречит аудиту (§4 строка 648). SKIP;
  вместо этого расширять наш формат controls-файла строками из §3.6.
* **rainrange.rs** — не ввод: фикс синхронизации диапазона высот дождевой heightmap
  (тик vs render). Отнести в графический трек удобств/фиксов; требует хуков render-phases
  (`apps/larp/src/hooks.rs:2285-2320`), которых у нас нет. ~100 строк + инфраструктура.
* **spatial_fallback.rs** — не ввод: диагностирует и обходит молчащие spatial-аудио
  endpoint'ы (SteelSeries Sonar и пр., их #2451/#3044): detour `SpatialAudioInit`
  `0x1E7F580` (пролог 11 байт, `hooks.rs:2091-2099`), retry с `force_stereo`
  (`0x9AEA534`) и перебор endpoint'ов. Полезно для стабильности звука; требует порт
  `detour.rs`. Рекомендация: взять в АУДИО-трек, не сюда. Флаг `VICTORY_SPATIAL_FALLBACK`.

---

## 4. Рекомендуемый порядок внедрения

Замечание к постановке: «сначала не-привязанные к билду: direct mouse camera? haptics?
prompts?» — direct camera, haptics и prompts как раз ПРИВЯЗАНЫ к образу (хук кода/слотов).
По-настоящему не привязаны: колесо, walk, drag, taps, touchpad-свайпы. Но поскольку билд
совпадает (§2), привязка не блокирует — порядок определяется инфраструктурой и объёмом.

| Этап | Содержание | Зависимости | Объём |
|---|---|---|---|
| **0. Инфраструктура** | Порт `callhook.rs` в victory-loader (+ открыть `tls::near`); заполнить `victory-game::KNOWN_BUILDS` хешем b99f876b… и завести таблицу offset'ов `hooks.rs`; install-окно в run.rs | нет | ~500 |
| **1. Чистые HLE quick wins** | Колесо→оружие, walk, puzzle drag, taps (§3.6) | нет (можно параллельно с 0) | ~350 |
| **2. Direct mouse camera** | mousehook + right_stick_mouse (§3.1) — главный выигрыш ощущения KBM | 0 | ~460 |
| **3. DualSense-пакет** | ps5_rumble + adaptive triggers/lightbar (подмена слотов, callhook не нужен) → haptics (свой трамплин) → touchpad-свайпы (§3.7-3.9) | 0 только для notch; триггеры/haptics независимы от callhook | ~3200 |
| **4. Vehicle-пакет** | seat/weapon-read (.data) → keyboard driving → auto-center → flight → LMB melee/ADS (§3.3-3.4) | 0 | ~1700 |
| **5. First person** | крошечный entry-hook (§3.2) | 0 | ~150 |
| **6. Map mouse** | самый плотный по хукам (§3.5); после обкатки 2/4 | 0, желательно 2 | ~1300 |
| **7. Prompts** | gfx.rs + перерисовка икон-муви (§3.10) — отдельная веха, только по запросу | порт gfx | ~4300 |
| **Вне трека ввода** | spatial_fallback → аудио-трек (нужен detour.rs); rainrange → графический трек | detour / phase-хуки | ~700 / ~100+ |

Этапы 1, 3 (триггеры/haptics) и 5 можно делать параллельно с 2/4 — файлы не пересекаются
(наш `gameinput.rs` делится между 1/2/4: сериализовать правки, как в аудите §5.2).
Дефолты: всё новое opt-in (`VICTORY_*`), поведение без флагов не меняется; после обкатки
кандидаты на дефолт-вкл при активном MnK: direct camera, колесо, prompts-auto (как у larp).
Каждая фича откатывается одним env-флагом; на чужом билде все build-зависимые фичи
отключаются сами (гарды хеша/пролога/слота).
