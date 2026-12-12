# Задание для ИИ-агента: аудит репозитория `larp-main` на предмет апгрейдов для нашего форка (`windows10`)

## 1. Цель задачи
Провести **глубокий сравнительный аудит** соседнего репозитория **`larp-main/`** (находится внутри корня нашего проекта: `c:\work\git\my-repos\fox\larp-main`) относительно **текущего состояния рабочей директории** нашего репозитория (`c:\work\git\my-repos\fox`, ветка `windows10`).

Выявить **только реально новые, ещё не внедрённые у нас** улучшения:
- оптимизации CPU / GPU / VRAM / I/O / дескрипторов / барьеров / write-watch / `victory-submit` / `victory-thin`;
- оптимизации и багфиксы шейдерного компилятора (`larp-shader` -> `victory-shader`) и замены шейдеров (`shaders/replace`);
- исправления крашей, TDR, дедлоков, утечек памяти, визуальных артефактов, совместимости Win10/Win11 и NVIDIA (RTX 4080 Super 16 GB + RTX 5090 32 GB);
- улучшения апскейлеров (DLSS / FSR / FrameGen), ввода, аудио, DirectStorage и инструментов профилирования.

**Важно:** на этом этапе нужен **только аналитический отчёт и план внедрения** в файл `docs/larp-main-audit-report.md` — **не редактируй исходный код нашего проекта и не меняй файлы в `larp-main/`**, не делай `git checkout` и `git commit`.

---

## 2. Обязательный контекст (прочитать в первую очередь)

> **Критически важно:** в рабочей директории ветки `windows10` сейчас лежат **незакоммиченные** изменения огромного Мега-пака (Волны 1–4 + Волна 5A + обновлённый 3-вкладочный GUI лаунчера) поверх коммита `04cf5c8`. Поэтому **сравнивай `larp-main` именно с текущими файлами на диске** (а не с `git HEAD`!).

Сначала прочитай два документа — в них зафиксирована вся наша история, метрики, уже внедрённые фичи и список отклонённых подходов:
1. `docs/windows10-optimization-progress.md` — полный отчёт по Win10-порту (Пакеты A–AN), **Раздел 7** (текущие узкие места: `tbl_hit`, `mk_lhit`, `ind`, `max list`, `rst+cls`, `victory-submit`), отклонённые подходы и **Раздел 9** (всё, что уже вошло в Мега-пак Волн 1–5A).
2. `docs/windows10-megapack-plan.md` — детальный список всех фич, уже перенесённых из веток `foxhound`, `victory-nvidia-repo` и `orig_update`.
3. При необходимости сверь актуальные настройки запуска и env-переменные в `apps/victory-launcher/src/config.rs` и `apps/victory-launcher/src/ui.rs`.

### Целевое железо пользователя
- **Основной тестовый ПК сейчас (приоритет №1):** **RTX 4080 Super (16 GB VRAM, Ada Lovelace)** + **Ryzen 7 7800X3D (8C/16T, single CCD)** + **64 GB DDR5-6000** (особенно важны 16 GB VRAM headroom, отсутствие priority-thrashing, снижение CPU-задержек `victory-submit` / `victory-thin`, DLSS + DLSS 3 FG 2x).
- **Второй ПК (после ремонта карты):** **RTX 5090 (32 GB VRAM, Blackwell)** + **Ryzen 9 9950X (16C/32T, dual CCD)** + Windows 10 22H2.
- **Сборочная ОС:** Windows 10 (обязательна совместимость с Win10 через динамический Agility SDK 620 — `apps/victory/src/agility.rs`, и одновременно с Win11).

---

## 3. Структура `larp-main/` и соответствие нашему репозиторию

`larp-main` — это Rust-форк того же проекта (VIctory), где крейты переименованы `victory-*` -> `larp-*`, плюс добавлены новые директории/инструменты:

| `larp-main/` | Наш проект (`windows10`) | Что смотреть в первую очередь |
|---|---|---|
| `larp-main/docs/environment-variables.md` | `docs/windows10-megapack-plan.md` | Быстрая инвентаризация ВСЕХ фич и `LARP_*`/`VICTORY_*` свитчей |
| `larp-main/docs/dstorage-submit-benchmark.md` | `crates/victory-hle/src/modules/dstorage.rs` | Ускорения DirectStorage / I/O / submit |
| `larp-main/docs/controls-and-input.md` | `crates/victory-hle/src/modules/gameinput.rs` | Улучшения ввода / ремаппинга / контроллеров |
| `larp-main/docs/troubleshooting-and-crashes.md` | `crates/victory-gpu/src/pipeline/journal.rs` | Фиксы известных крашей / TDR |
| `larp-main/crates/larp-gpu/` | `crates/victory-gpu/` | Ядро GPU: `host`, `descriptor`, `draw`, `list`, `shadow`, `land`, `watch`, `resource`, `texture`, `pool`, `residency`, `streamline`, `pipeline`, `indirect`, `queue` |
| `larp-main/crates/larp-shader/` | `crates/victory-shader/` | Новые проходы оптимизации, багфиксы wave64/32, BVH/RT/HWRT, LDS, codegen |
| `larp-main/shaders/replace/` | *(нет у нас)* | Что именно подменяется и какой эффект (производительность/артефакты) |
| `larp-main/crates/larp-hle/` | `crates/victory-hle/` | `xmem`, `dstorage`, `kernel`, `audio`, `dsp`, `gameinput`, `xboxbvh`, `fidelityfx`, `xasync`, `lifecycle` |
| `larp-main/crates/larp-formats/` | `crates/victory-formats/` | `bcpack` (SIMD/алгоритмы), `texture` (detile/layout) |
| `larp-main/crates/larp-loader/` | `crates/victory-loader/` | Патчи инструкций, TLS, write_sites, publish, frame_rate, resolution |
| `larp-main/crates/larp-pipeline/` | `crates/victory-pipeline/` | Кэширование, параллелизм, pruning |
| `larp-main/crates/larp-game/` и `apps/larp/` | `crates/victory-game/` и `apps/victory/` | Новые патчи билда, display/agility/warm/caches/CLI |
| `larp-main/crates/larp-tracy/` и `larp-main/tools/` | *(нет у нас)* | `tools/descriptor_locks.rs`, `tools/frame-report`, `tools/measure`, Tracy-интеграция — понять, есть ли в `descriptor_locks.rs` решения под наши lock-bottlenecks (`mk_lhit`, `tbl_hit`, `kept`) |

*(Рекомендация по экономии контекста: начни с `larp-main/docs/environment-variables.md`, `larp-main/README.md`, `larp-main/Cargo.toml` и списка файлов в `larp-main/crates/larp-gpu/src` и `larp-main/crates/larp-shader/src`, чтобы быстро отсечь то, что уже есть у нас после Мега-пака, и сфокусироваться на реальной дельте.)*

---

## 4. Жёсткие инварианты и ограничения нашего проекта (НЕ нарушать)

При оценке применимости любой фичи из `larp-main` обязательно учитывай:
1. **НЕ предлагать внешний `victory-profile` / вынос встроенных таблиц** — у нас принципиально сохранены встроенные таблицы BCPack (`bcpack_bc2_tables.rs` и др.) и встроенные патчи в `victory-game`/`victory-loader`.
2. **НЕ ломать проверенные Win10-инварианты:**
   - `MAX_VIEW_BUCKETS = 4`, `SPREAD_CHUNK = 64 MiB` в `watch.rs`;
   - Enhanced Narrow Barriers (`VICTORY_NARROW_*` + `BarScratch` TLS);
   - `ListViews` (65k) + per-texture `HostTexture::view_gen` + `SharedTables` (`RwLock`) + `raw_view_cached_gpu` + lock-free `kept_raw`;
   - `CARD_COMPARE_BATCH` + Copy Engine `sync_bake` (`ahead::drain()`);
   - динамический Agility SDK 620 (`apps/victory/src/agility.rs`) и наш нативный Rust Win32 GUI лаунчер (`apps/victory-launcher/` — C# лаунчеры не нужны).
3. **Коллизии слотов шейдеров в `victory-shader`:**
   - У нас заняты: `SLOT_CODE_TABLE = 249` (`t249`), `SLOT_WAVE_SCRATCH = 249` (`u249`), `SLOT_VIEW_ADDRESSES = 250`, `SLOT_PAIR_MISSES = 250`, `SLOT_SAMPLED = 251`, `USER_PIXEL_MASK = 0x108`, `USER_GROUPS_X = 0x109`, `USER_GROUPS_Y = 0x10a`.
   - Если в `larp-shader` есть новые служебные слоты/константы — сразу укажи риск коллизии и безопасные номера слотов.
4. **Уже проверенные и отклонённые подходы (не предлагать повторно, если в `larp-main` нет принципиального исправления их корневой причины):**
   - `VICTORY_SLOTS_BITMAP=1` (артефакты пятен на персонажах);
   - `VICTORY_ALIAS_TARGETS=1` (блочные артефакты);
   - `VICTORY_PORT_CONSTANTS=1` на NVIDIA;
   - `VICTORY_SEND_CHANGED=1`;
   - агрессивный `Copy Queue DMA` (`VICTORY_UPLOAD_QUEUE > 0`) на Win10 без устранения WDDM-фризов.
5. **Окружение Windows / PowerShell 5.1:** никаких `&&` в PowerShell-командах; кодировка UTF-8 без BOM.

---

## 5. Что должно быть в итоговом отчёте (`docs/larp-main-audit-report.md`)

Создай структурированный отчёт на русском языке в `docs/larp-main-audit-report.md` со следующими разделами:
1. **Идентификация `larp-main`:** от какой базовой ревизии/ветки он ответвился (по коду/докам), насколько он новее или параллелен нашему Мега-паку (Волны 1–5A), какие уникальные подсистемы содержит (`larp-tracy`, `shaders/replace`, `tools/*`, и т.д.).
2. **Уже есть у нас (дедупликация):** краткий список крупных фич `larp-main`, которые уже полностью перенесены в нашу рабочую директорию `windows10` (чтобы не тратить время на повторное портирование).
3. **Топ-находки для апгрейда нашего проекта — сгруппированные по волнам (Волна A / B / C):**
   - **Волна A (Низкий риск, высокий ROI — брать в первую очередь):** багфиксы, стабильность, точечные CPU/GPU/VRAM-ускорения (особенно бьющие по нашим узким местам из Раздела 7 `docs/windows10-optimization-progress.md` и под 16 GB VRAM на RTX 4080 Super).
   - **Волна B (Средний риск / средний-высокий ROI — opt-in или отдельные фичи):** крупные архитектурные улучшения GPU/HLE/DirectStorage/инструментов.
   - **Волна C (Шейдерный компилятор `larp-shader`, `shaders/replace`, HWRT/RayQuery если есть):** отдельно с оценкой влияния на кэш шейдеров (`t-*`) и слоты `249–251`.
   - Для **каждого** пункта обязательно указать:
     - точные пути и символы в `larp-main/...` и целевые файлы в нашем `crates/...` / `apps/...`;
     - суть механизма (конкретно, без воды);
     - ожидаемый эффект (FPS / ms / VRAM / стабильность на 4080 Super + 7800X3D и 5090 + 9950X);
     - риски, конфликты с нашим кодом и нужен ли флаг отката / интеграция в GUI лаунчера.
4. **Что НЕ брать (Skip list):** список фич из `larp-main`, которые нам не подходят (с короткой причиной: дублирует наше, ломает Win10/инварианты, только под Linux/Wine/AMD, локализация/ребрендинг и т.д.).
5. **Рекомендуемый порядок внедрения (параллельные треки):** как разбить одобренные пункты на непересекающиеся по файлам треки для быстрого последующего портирования.
