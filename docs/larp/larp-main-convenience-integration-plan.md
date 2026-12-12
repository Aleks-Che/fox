# План внедрения удобств larp-main (раунд 3)

- **Дата:** 2026-12-09. **База:** `windows10`, HEAD `bc1f496` (раунды 1–2 + версионирование).
- **Изучение:** `docs/larp-main-convenience-study/{c-input,c-visual,c-ux}.md`.
- **Цель (пользователь):** игровые удобства тоже внедрить.
- **Ключевой finding (все 3 отчёта):** наш тайтл = билд larp `game_scarlett_master.exe` 1.0.2.1, BLAKE3 `b99f876b74d4a77f…` (`victory-loader/lib.rs:76` = `larp-loader/hooks.rs:7`). Offset'ы/хеши/сигнатуры переносимы 1:1; larp-хуки guarded (на чужом билде сам отключается). Лицензии GPL-3.0 совместимы, атрибуции Darner/VIscosity/lobomfz сохранять.

## 0. Инфраструктура (предусловие для хуков)
- **callhook/detour движок** (~450 строк порт, C-INPUT; наш `tls::near` есть). Нужен для: direct mouse camera, keyboard driving, vehicle, firstperson, mapmouse, HUD viewport, settings-manager.
- **`victory-game::KNOWN_BUILDS`** заполнить (сейчас пуст).
- Окно установки хуков: `run.rs` до `spawn_main`.
- ⚠️ Дизайн-вопрос: C-INPUT callhook ~450 (tls::near) vs C-UX settings-detour 38KB+iced-x86. Выбрать один движок; settings-manager (Phase 3) может потребовать более полный detour.

## Phase 1 — Без хуков тайтла (билд-независимо, дёшево, безопасно)
| Фича | Источник | Объём | Флаг |
|---|---|---|---|
| NO_TEARING toggle | C-VISUAL | ~10–20 | `VICTORY_NO_TEARING` |
| SKIP_INTRO/SKIP_BINK | C-VISUAL | ~420 | `VICTORY_SKIP_INTRO`/`SKIP_BINK` (обёртки 9 импортов Bink, ImportResolver идентичен) |
| DARK_TITLE (DWM заголовок) | C-VISUAL | малая | `VICTORY_DARK_TITLE` |
| EXPOSURE ±2 EV | C-VISUAL | ~100–150 | `VICTORY_EXPOSURE` (compose.rs single + 5-й root-constant) |
| колесо→оружие, walk-клавиша, puzzle-drag, taps | C-INPUT | ~350 | opt-in `VICTORY_*` |
| haptics WASAPI (свой трамплин) | C-INPUT | средняя | `VICTORY_HAPTICS` (микшер 0x4E59960, callhook не нужен) |
| touchpad-свайпы | C-INPUT | средняя | opt-in |
| zip-logs | C-UX | ~20KB адапт | `victory zip-logs` (Store-zip, sanitize; наши crashes.log/profile/TOML) |
| advisor XMP/EXPO + heap<1GiB | C-UX | 6.4KB | read-only SMBIOS Type 17, без админа; дополняет nv-profile |
| live-канал launcher→runtime | C-UX | ~5–15KB | файл/pipe + polling; первая итерация texture_detail (`ask_texture_detail` уже live-ready resource.rs:1596) |
| NO_MODS kill-switch | C-UX | малая | `VICTORY_NO_MODS` (наш чистый DLL-loader main.rs:396 уже есть) |

## Phase 2 — Хуки геймплея (нужен Phase 0)
| Фича | Вердикт | Хук | Объём |
|---|---|---|---|
| **direct 1:1 mouse camera** | LARP-BETTER (наш stick-эмулятор хуже) | `look_pull` 0xE4E3D0 | средняя |
| keyboard driving + vehicle auto-center | LARP-BETTER | vehicle seat-read | средняя |
| firstperson | COMPLEMENTARY | крошечный хук | малая |
| LMB melee / ADS / flight | COMPLEMENTARY | после vehicle seat-read | средняя |
| DualSense adaptive triggers/lightbar/PS5 rumble/R2 notch | LARP-BETTER | HID | средняя |
| mapmouse | COMPLEMENTARY | ~15 хук-сайтов | поздним этапом |
| HUD_PLACEMENT/SCALE | LARP-BETTER experimental | viewport-хук радарных draw по хешам | ~250–350, нужна капчура-верификация |

## Phase 3 — Крупное / отложенное (по запросу)
| Фича | Объём | Решение |
|---|---|---|
| **HDR10 output** | ~400–500 | LARP-BETTER; блокер composite RGBA8 (host.rs:15694); нужно HDR-железо. Отдельная веха |
| **Prompts (подсказки кнопок)** | ~4300 (gfx.rs ~35KB в victory-formats) | последним; C-UX отмечает PS-иконки 135KB build-зависимый UI-хук — уточнить скоуп |
| **live-настройки settings-manager** (FPS-cap/gamma/motion blur) | detour 38KB+iced-x86 | ОТЛОЖИТЬ: untested-поля вслепую нельзя; нужен полный detour |
| **F9 perf-overlay** | ~40KB | ОТЛОЖИТЬ после live-канала |
| **en-локализация** | механизм 21KB + контент 425KB | ОТЛОЖИТЬ (11 языков не нужно; механизм чистый) |
| **полный F10 overlay** | 270KB + реестр 38KB | НЕ БРАТЬ (дублирует 6-вкладочный лаунчер; Controls тянет 700KB input). Вместо — live-канал (Phase 1) |

## НЕ БРАТЬ (обосновано)
- SDL3-бэкенд (внешняя DLL), script.rs (наш record/replay богаче), stats.rs, controls.ini/F10-профили.
- STRETCH (у нас FIT_BARS=0 + чекбокс).
- ASI/winmm-proxy/LARP_HOST_NAME (PEB-имперсонация, AV/DMCA-риски; наш чистый DLL-loader есть), MFG.
- LARP_TRAINER (input-hold для стороннего чит-меню Z-ROX, вне scope).
- spatial_fallback.rs → аудио-трек (нужен detour); rainrange.rs → графический трек.

## Треки (disjoint по файлам) и очерёдность
- **T-INFRA**: callhook/detour + KNOWN_BUILDS (victory-loader/victory-game/run.rs). Первым.
- **T-VISUAL1**: no-tearing, dark-title, exposure (victory-gpu compose/host presenter). Без хуков.
- **T-BINK**: skip-intro/bink (victory-hle bink + run.rs ImportResolver). Без хуков.
- **T-INPUT1**: колесо/walk/puzzle/taps/haptics/touchpad (victory-hle gameinput). Без хуков (haptics свой трамплин).
- **T-UX1**: zip-logs, advisor, live-канал, no-mods (apps/victory + launcher). Без хуков.
- **T-INPUT2** (после T-INFRA): direct mouse camera, keyboard driving, vehicle, firstperson, LMB/ADS/flight, DualSense triggers (gameinput + хуки).
- **T-HUD** (после T-INFRA): HUD placement/scale (draw.rs viewport).
- **T-MAPMOUSE** (после T-INPUT2): mapmouse.
- **Phase 3** отдельно: HDR10, prompts, settings-manager, F9, i18n.
- GUI-лаунчер: новые флаги финальным проходом (как S7 раунда 2).

## Инварианты
- Все новые фичи opt-in `VICTORY_*`, дефолт = текущее поведение.
- Не трогать кэш шейдеров без необходимости (HUD viewport-хук — draw.rs, не victory-shader; exposure — compose, не транслятор).
- Хуки guarded (хеш/пролог/слот билда), fail-safe на чужом билде.
- PowerShell 5.1 без &&; UTF-8 без BOM; бинарники не коммитить; атрибуции сохранять.
- clippy --workspace --all-features 0; тесты --skip watch:: --skip shadow:: --test-threads=1.

## Решение пользователя по скоупу
- **Phase 0+1+2 + HDR10 + Prompts** — внедрять.
- Отложены: settings-manager live (detour+iced-x86, untested), F9 overlay, en-локализация, полный F10 overlay.
- НЕ брать: ASI/winmm-proxy/TRAINER, SDL3, script.rs, stats.rs, STRETCH.

## Журнал выполнения (волны по 2–3 агента, disjoint по файлам)

### Волна A
| Трек | Файлы | Статус |
|---|---|---|
| T-INFRA | victory-loader callhook.rs + tls::near pub, victory-game KNOWN_BUILDS | ✅ `e40ed43` (solo): callhook 3 теста, loader 81, game✅ |
| T-INPUT2 mouse camera | mousehook.rs + gameinput адаптеры + lifecycle/run.rs | ✅ `d22dc37` (solo): hle 244, victory 53+2; дефолт stick opt-in, live-проверка на риге |
| T-INPUT2 остальное | keyboard driving/vehicle/firstperson/DualSense triggers/LMB/ADS | pending solo (хуки, callhook готов) |
| T-VISUAL1 | victory-gpu compose.rs/host.rs (no-tearing, exposure), victory-hle theme.rs/lifecycle (dark-title) | ✅ `c8bee9d` (solo): clippy 0, hle 241, gpu 672/1 предсущ. |
| T-UX1 ч.1 | apps/victory advisor.rs/main.rs/nvprofile.rs (advisor XMP/EXPO+heap, NO_MODS) | ✅ `31dd7ca` (solo): victory 53+2 |
| T-BINK | victory-hle bink.rs + run.rs SkipMovies (skip-intro/bink) | ✅ `b916e53` (solo): hle 243, victory 53+2 |
| T-INPUT1 | gameinput: колесо→оружие, walk, puzzle-drag, taps (чистый HLE) | ✅ `35e6490` (solo): hle 252 (+8 тестов) |
| firstperson | hle firstperson.rs (хук селектора камеры, F7) | ✅ `5149fd1` (solo): hle 253 |
| T-UX1 ч.2 | apps/victory ziplogs.rs (`victory zip-logs`) | ✅ `4009612` (solo): victory 60 (+7 тестов) |
| T-UX1 ч.3 | live-канал: hle live.rs + gpu ask_texture_detail pub + launcher live.rs | ✅ `f5b3ac6` (solo): hle 255, launcher 13; слайдер — в GUI-проходе |
| T-INPUT2 остальное | vehicle: keyboard driving + auto-center + weapon-read (LMB melee/ADS) | ✅ `d789dd0` (solo): hle 261; flight-клавиши не портированы |
| GUI-финал | launcher: вкладка «Удобства (раунд 3)», кнопки live-детализации и zip-logs | ✅ `e06fc00` (solo): launcher 14; clippy workspace 0 |
| Релиз | `cargo build --release -p victory -p victory-launcher` | ✅ victory.exe 18 365 440 B, launcher 1 068 032 B; `victory --version` → `0.1.0 (e06fc00, 2026-12-11)` |
| T-INPUT2 DualSense | adaptive triggers/lightbar/PS5 rumble + haptics (WASAPI) + touchpad | pending (см. ниже) |
| T-MAPMOUSE | hle mapmouse.rs + lifecycle/gameinput/mousehook/run.rs | ✅ `57b0e72`: hle 271 (+10 тестов); opt-in `VICTORY_MAP_MOUSE=full\|wheel`; модуль писал субагент (упал по лимиту токенов до подключения) — интегрировал и починил координатор |
| flight-клавиши | gameinput `flight_*` + flight_mouse, mousehook | ✅ `e1462a5`: hle 272; пилотское кресло, aircraft-схема пада |

### Финальная волна (2026-12-12, 7 субагентов + координатор)
| Трек | Файлы | Статус |
|---|---|---|
| Фиксы Мегапака (3 бага) | `victory-gpu/{texback,list,draw}.rs` | ✅ `FootprintKey` + `Dimension`, `clear_indirect()` перед `ClearState(None)`, удалён небезопасный сырой указатель `resolved_pipeline` |
| **T-HUD** | `victory-gpu/{hud_layout,draw,lib}.rs`, `apps/victory/src/run.rs` | ✅ `VICTORY_HUD_PLACEMENT`, `VICTORY_HUD_SCALE` (opt-in; `hud_virtual.rs` отложен из-за конфликта с `native_1440p.rs` offline-патчем) |
| **T-HDR** | `victory-gpu/{hdr,compose,shader_sources,host,queue,lib}.rs`, `victory-hle/modules/display.rs` | ✅ Нативный HDR10 (`VICTORY_HDR`, `VICTORY_HDR_MAX_NITS`, `VICTORY_HDR_PAPER_WHITE`), PQ/BT.2020 `compose.rs`, 2-plane HDR10 base selection в `queue.rs`, `display::try_enable_hdr` |
| **T-PROMPTS** | `victory-loader/{detour,tls,windows,lib}.rs` (`iced-x86`), `victory-formats/gfx.rs`, `victory-game/{pad,prompts*}.rs`, `apps/victory/src/run/{mod,prompts}.rs` | ✅ Scaleform `gfx.rs`, GDI `font.rs`, PlayStation/KeyCaps, `VICTORY_PROMPTS=auto\|keys\|playstation\|xbox` (opt-in), раскладка клавиатуры + бинды |
| **DualSense + Haptics + Touchpad** | `victory-loader/{ps5_rumble,vehicle_notch}.rs`, `victory-hle/modules/gameinput/{playstation,ps5_trigger,haptics,touchpad,hid}.rs`, `mapmouse.rs`, `lifecycle.rs`, `kernel.rs`, `apps/victory/src/run.rs` | ✅ Адаптивные триггеры (`0x65F1CF0`), lightbar, LEDs, `vehicle_notch`, `ps5_rumble`, WASAPI-haptics (`0x4E59960`), тачпад-жесты + зум карты, гарантированный сброс на выходе/панике |
| **C2 HWRT (DXR 1.1)** | `victory-shader/emit/{rayquery,sites,sites/plan,sites/table,shader,lower,by_hash,mod}.rs` + `victory-gpu/{rt,bvh,draw,pipeline/host,host,list,dxr,ambient,watch,shader_cache,shader_sources,shaders}.rs` + `victory-hle/modules/xboxbvh.rs` + `apps/victory/src/run.rs` | ✅ Полный стек DXR 1.1 inline RayQuery + хостовые TLAS/BLAS (`VICTORY_HW_RT=1`, opt-in OFF), свободные слоты C1 (`t245..=t248`, `u247`, `USER 0x10b..=0x10e`), `scoped_sources()` B1, гейт `D3D12_RAYTRACING_TIER_1_1` + fallback, валидация `dxil.dll` 3/3 |
| **GUI-лаунчер (финал)** | `apps/victory-launcher/src/{config,ui}.rs` | ✅ Дефолт `all_mips=false` (16 ГБ VRAM safe), 8-я вкладка «DualSense / HDR / HUD», добавлены `mapmouse`, `flight_mouse`, `prompts`, `hdr`, `hud`, `dualsense`, `hw_rt` (16/16 тестов) |

## Что осталось (вне основного скоупа / на будущее)
- `N20` продюсер quad-mask вариантов (сейчас prewarm базовых PSO).
- `hud_virtual.rs` (`VICTORY_EXPERIMENTAL_VIRTUAL_HUD=1`, требует переработки совместимости с `native_1440p.rs`).
- Сознательно отложенные Phase 3: live `settings-manager`, F9 overlay, `en`-локализация, `rainrange.rs`, `spatial_fallback.rs`.

## Проверки на риге (отложены, машина без GPU)
- `VICTORY_HW_RT=1` (DXR 1.1 на RTX 4080 Super / 5090), HDR10 на HDR-дисплее, `VICTORY_PROMPTS=auto|keys|playstation`, DualSense триггеры / WASAPI-haptics / тачпад на физическом паде, `VICTORY_HUD_PLACEMENT`/`SCALE` на ultrawide, `VICTORY_MAP_MOUSE`, `VICTORY_FLIGHT_MOUSE`, mouse camera, exposure, skip-intro/bink, firstperson, vehicle, advisor, live-канал, zip-logs, B12, opt-in'ы раунда 2.
