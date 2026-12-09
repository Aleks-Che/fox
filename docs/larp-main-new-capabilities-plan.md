# План внедрения **новых возможностей** из `larp-main` (без A/B-замеров и сравнений)

- **Дата:** 2026-12-09
- **База:** ветка `windows10`, `HEAD = e8b3b84`, рабочее дерево чистое.
- **Связанный документ:** `docs/larp-main-audit-report.md` (полный аудит). **Этот план — его подмножество.**
- **Статус:** только план. Исходники не изменялись.

---

## 0. Критерий отбора: что значит «не связанное с нашим»

В этот план вошли **только те находки, которых у нас нет вообще** — новые подсистемы, инструменты, диагностики и возможности. Они **добавляются**, а не «улучшают наш горячий путь», поэтому:

- **не нужно** мерить FPS / ms / p95 «до и после»;
- **не нужно** сравнивать с нашей текущей реализацией (её просто нет);
- **не нужно** трогать наши узкие места (`mk_lmiss`, `mk_lhit`, `tbl_hit`, `roots`, `rst+cls`, `copies`, `asking`, `max list`);
- **критерий приёмки — функциональный:** тесты, D3D12 Debug Layer, корректный fallback, отсутствие регрессий в существующих тестах.

### 0.1. Что осознанно НЕ вошло (осталось в аудите, требует замеров)

Все оптимизации наших существующих горячих путей: `LARP_OPT_VIEW_MIRROR`, `LARP_FAST_HEAP_TABLES`, `LARP_OPT_LIST_REUSE`, `LARP_OPT_RELEASE_HELD`, `LARP_OPT_COPY_BATCH`, `LARP_OPT_SKIP_UNTOUCHED_LISTS`, `LARP_DESCRIPTOR_STRIPES`, а также `LARP_GUARD_HOT`, HWRT/rayquery (Волна 5B) и `LARP_WAIT_SPIN_US`.

### 0.2. Коррективы: что я считал новым, но у нас УЖЕ ЕСТЬ (проверено grep'ом)

**Не брать повторно:**

| Находка `larp-main` | Наш существующий эквивалент (точное место) |
|---|---|
| `LARP_SHADER_SAVE=<dir>` (дамп `.cdxil` + трансляции) | **`VICTORY_SHADER_SAVE`** — `crates/victory-gpu/src/pipeline.rs:254-260`. Плюс `VICTORY_EMIT_DUMP` (`translate.rs:255`), `VICTORY_DUMP_MATCH` (`:526-541`), `VICTORY_FAIL_DUMP` (`:555`) — у нас **богаче** |
| Дамп стеков всех потоков | **`crates/victory-loader/src/stacks.rs`** уже есть целиком: `dump_stacks_on_schedule()` (`VICTORY_STACKS=<сек>`), `dump_stacks()`, `other_threads()`, `frames_of()`, `start_of()`, `name_of()`. Новым является **только триггер** (см. N8) |
| `LARP_DSTORAGE_STAGING_MB` | **`VICTORY_DSTORAGE_STAGING_MB`** — `crates/victory-hle/src/modules/dstorage.rs:358-368` (с floor 256 MiB), плюс наш собственный `VICTORY_DSTORAGE_STAGING_NEXT` (`:373-381`). Новым является **только бенчмарк** (см. N16) |
| `LARP_GUARD_HOT` | **`VICTORY_GUARD_HOT`** — `crates/victory-gpu/src/watch.rs:2889, 3098, 4168-4182` (`hot_rest`, renderer port #6) |
| `LARP_OWNERLESS_VIEWS` | **`VICTORY_OWNERLESS_VIEWS`** — `descriptor.rs:1275-1284`, дефолт тоже `1<<20` |
| `LARP_WAIT_SPIN_US` | **Не брать в этот план.** У нас есть `VICTORY_WAIT_SPIN` (`shadow.rs:2217-2232`, clamp 2000 µs) — но это **другое**: спин GPU-распределения работы, а не спин title-ожиданий. При этом **мы вообще не хукаем** `WaitForSingleObject`/`Sleep` тайтла (0 `hle_export!(WaitFor…/Sleep)`), т.е. перенос требует **новых HLE-хуков** и меняет семантику синхронизации тайтла → отдельная задача с риском, не «добавление как есть» |
| `LARP_MEMORY_ORPHANS` | **Требует предварительной проверки.** У нас 21 хит `IDLE_FRAMES` и 1 `orphaned` вне `memory.rs` — вероятно, эквивалент уже есть в `shadow.rs`/`resource.rs` (`let_go_idle`, амортизированный `forget_resource`). Сначала locate-шаг, потом решение |

---

## 1. Реестр новых возможностей

Класс новизны: **NEW-FILE** = создаётся новый файл/крейт/каталог; **WIRING** = добавляется в существующий файл; **SHADER** = требует правки `crates/victory-shader` (влияет на кэш).

| ID | Возможность | Источник в `larp-main` | Наш target | Класс | Правка `victory-shader` |
|---|---|---|---|---|---|
| **N1** | NVAPI CPU-Visible VRAM (CVV) | `crates/larp-gpu/src/nvapi.rs:1-253` | новый `crates/victory-gpu/src/nvapi.rs` + `host.rs:15844-15900` | NEW-FILE | нет |
| **N2** | Байтовые offset-вьюхи (`ID3D12Device15`) | `crates/larp-gpu/src/byteviews.rs:18-45, 69, 119` | новый `crates/victory-gpu/src/byteviews.rs` + `descriptor/host.rs` | NEW-FILE | нет |
| **N3** | 4-тировые WDDM residency-приоритеты | `crates/larp-gpu/src/residency.rs:1-331` | новый `crates/victory-gpu/src/residency_priority.rs` + `host.rs:498-508` | NEW-FILE | нет |
| **N4** | Пол по свободной физической RAM | `crates/larp-gpu/src/host.rs:1179-1205` | `crates/victory-gpu/src/residency.rs` + `shadow.rs` | WIRING | нет |
| **N5** | Потолок кэша неиспользуемых mip'ов | `crates/larp-gpu/src/mips.rs:1690-1720` (`kept_limit`, `kept_cap`) | `crates/victory-gpu/src/texture.rs`, `texback.rs` | WIRING | нет |
| **N6** | Уровни детализации streamed-текстур | `crates/larp-game/src/settings.rs:432-441` | `crates/victory-gpu/src/resource.rs` (`want_level`) + лаунчер | WIRING | нет |
| **N7** | NVIDIA Aftermath crash dumps | `crates/larp-gpu/src/aftermath.rs` (17.6 KB) | новый `crates/victory-gpu/src/aftermath.rs` + feature | NEW-FILE | нет |
| **N8** | Триггер «стеки при watchdog-kill» | `crates/larp-loader/src/crash.rs:385-401` | `crates/victory-loader/src/crash.rs` (зовёт наш `stacks::dump_stacks()`) | WIRING | нет |
| **N9** | Отключение watchdog'а тайтла | `apps/larp/src/run.rs:961-1000` (`QuietTitleWatchdog`), `larp_loader::watchdog_quit_flag` | `crates/victory-loader/src/lib.rs` + `apps/victory/src/run.rs` | WIRING | нет |
| **N10** | Выключатель Agility runtime | `apps/larp/src/agility.rs:22-52` | `apps/victory/src/agility.rs` | WIRING | нет |
| **N11** | Ручной пропуск пайплайнов по хэшу | `crates/larp-gpu/src/pipeline/make.rs:2424-2449` | `crates/victory-gpu/src/pipeline/make.rs` | WIRING | нет |
| **N12** | Tracy-крейт (zero-cost instrumentation) | `crates/larp-tracy/` (lib.rs 16 KB + Cargo.toml) | новый `crates/victory-tracy/` + `[profile.tracy]` | NEW-FILE | нет |
| **N13** | Оконный отчёт по frame-таймингам | `tools/frame-report/` (7 KB + тесты 9 KB) | новый `tools/frame-report/` | NEW-FILE | нет |
| **N14** | Редактируемый отчёт замера + PresentMon | `tools/measure/` (analyze.py 34.5 KB + schema + тесты) | новый `tools/measure/` | NEW-FILE | нет |
| **N15** | Бенчмарк маппинга descriptor-локов | `tools/descriptor_locks.rs:1-120` | новый `tools/descriptor_locks.rs` | NEW-FILE | нет |
| **N16** | Бенчмарк DirectStorage submit | `crates/larp-hle/src/modules/dstorage/submit_bench.rs` + `docs/dstorage-submit-benchmark.md` | новый `crates/victory-hle/src/modules/dstorage/submit_bench.rs` | NEW-FILE | нет |
| **N17** | `nv-profile` (NVIDIA shader heap) | `apps/larp/src/nvprofile.rs` (16.4 KB) | новый `apps/victory/src/nvprofile.rs` + CLI + кнопка лаунчера | NEW-FILE | нет |
| **N18** | Warm-манифест блобов | `crates/larp-gpu/src/pipeline/manifest.rs:18-66` | новый `crates/victory-gpu/src/pipeline/manifest.rs` | NEW-FILE | нет |
| **N19** | Hot-PSO residency `drawn-pipelines.txt` | `crates/larp-gpu/src/pipeline/created.rs:62, 157-158, 202-209, 365-369` + `make.rs:425-480` | `crates/victory-gpu/src/pipeline/known.rs` / `library.rs` + `make.rs` | WIRING | нет |
| **N20** | Quad-mask варианты: не ждать / прогревать | `crates/larp-gpu/src/pipeline/make.rs:725-731` | `crates/victory-gpu/src/pipeline/make.rs` | WIRING | нет |
| **N21** | RAM-aware число pipeline-workers | `crates/larp-gpu/src/pipeline/make.rs:1935-1980` | `apps/victory/src/warm.rs` + `pipeline/make.rs` | WIRING | нет |
| **N22** | `VirtualLock` страниц APU-хипа | `crates/larp-hle/src/modules/audio.rs:63-64, 175-195, 234-246` + `lock_audio_pages` | `crates/victory-hle/src/modules/audio.rs` | WIRING | нет |
| **N23** | FG-пейсинг от готовности кадра GPU | `crates/larp-gpu/src/dlssfg.rs:2369-2392` | `crates/victory-gpu/src/streamline.rs` + `streamline/plan.rs` | WIRING | нет |
| **N24** | Ограниченный параллельный пул компиляции HLSL | `apps/larp/build.rs:169-180, 291-313` | `crates/victory-gpu/build.rs` (`precompile()`) | WIRING | нет |
| **N25** | Loop report (лимиты итераций) | `crates/larp-gpu/src/loopreport.rs` + `larp-shader/src/lib.rs:134` | новый `crates/victory-gpu/src/loopreport.rs` + `victory-shader/src/emit/` | NEW-FILE | **да** |
| **N26** | Mesh edge flags (9 бит + флаг) | `larp-shader/src/lib.rs:133` | `crates/victory-shader/src/emit/mesh_link.rs` | WIRING | **да** |

**Итого: 26 пунктов, из них 24 не трогают `victory-shader`** (т.е. **не инвалидируют кэш 25 789 шейдеров**).

---

## 2. Пакеты внедрения

Порядок пакетов = порядок внедрения. Внутри пакета пункты независимы, если не указано иное.

---

### Пакет 1 — «Инструменты наблюдения» (делать первым)

**Почему первым:** эти пункты не меняют поведение игры вообще, но дают возможность **видеть**, что происходит, на единственной доступной тестовой машине. Они не требуют замеров «до/после» — их приёмка = «инструмент запускается и выдаёт корректный результат».

#### N12. Крейт `victory-tracy`

- **Источник:** `larp-main/crates/larp-tracy/src/lib.rs` (16 KB) + `Cargo.toml`.
- **Что создать:** `crates/victory-tracy/` (новый workspace-member), `[profile.tracy] inherits = "release"` в корневом `Cargo.toml`, отдельный `CARGO_TARGET_DIR` (у нас уже есть практика `target-diag`).
- **Зависимости (точные версии из их `Cargo.toml`):**
  `tracy-client = "=0.19.0"`, `default-features = false`, features `["enable", "ondemand", "only-localhost", "broadcast"]`;
  `tracy-client-sys = "=0.30.1"` (пинится только ради версии протокола **Tracy 0.14.1**);
  `windows-sys` optional, features `["Win32_Foundation", "Win32_System_Threading"]`.
  Всё optional, включается feature `tracy`.
- **API перенести:** `ON` (`cfg!(feature = "tracy")`), `connected()`, `zone!`, `zone_fine!` (только при `VICTORY_TRACY_FINE=1`), `location!`/`Zone::at`/`Zone::named`, `frame_mark`/`frame_mark_named!`, `plot!`, `message!`, `CardRow` (зоны по часам GPU, строка на очередь), `thread_name`/`title_thread_name`.
- **Сознательно НЕ включать** (как у них): system tracing, context switches, sampling, call stacks (нужен ETW), crash handler (у нас свой в `victory-loader`), отправку кода программы.
- **Ключевое свойство:** без feature **все макросы компилируются в ничто** — аргументы type-checked, но не вычисляются. Сбор без profiler'а ничего не собирает (`ondemand`), слушает только `127.0.0.1:8086` (`TRACY_PORT`).
- **Куда вставлять зоны (первый проход, минимально):** `host.rs` сабмит (`small_and_heap_send`-аналог), `list/thin.rs` replay, `pipeline/make.rs` ожидание PSO, `watch.rs` asking. **Только `zone!`, не `zone_fine!`** на первом проходе.
- **Приёмка (функциональная):**
  1. `cargo build --release` **без** feature — бинарник побайтово эквивалентен по поведению, тесты проходят;
  2. `cargo clippy --workspace --tests -- -D warnings` — 0 предупреждений;
  3. сборка с `--features tracy` успешна; без подключённого profiler'а накладных расходов нет (проверяется тем, что `connected() == false` и зоны не создаются);
  4. `tracy-profiler` подключается к `127.0.0.1:8086`, зоны видны, `frame_mark` даёт кадры.
- **Флаг:** feature `tracy` + `VICTORY_TRACY_FINE=1`. GUI-переключатель не нужен (это сборка, не runtime).

#### N13. `tools/frame-report`

- **Источник:** `larp-main/tools/frame-report/frame_report.py` (7 KB), `README.md`, `test_frame_report.py` (9 KB).
- **Что создать:** `tools/frame-report/` у нас (каталога `tools/` нет).
- **Механизм:** Python 3.9+, только стандартная библиотека. Читает наш лог, выбирает окно `[start, end)` по timestamp'ам presentation-summary, пишет CSV (отдельные отчёты) + JSON.
- **Важные свойства, которые нужно сохранить при адаптации к нашему логу:**
  - FPS считается из **frame-weighted milliseconds**, не из среднего FPS;
  - JSON даёт **медиану оконных P95** и максимальный интервал; **полный P95 нельзя восстановить из оконных перцентилей** — это явно зафиксировано в их README;
  - границы окна обязаны содержать `Z` или числовое смещение (`+05:30`); отсутствующие смещения, невалидные timestamp'ы и пустые/перевёрнутые интервалы **отвергаются**;
  - опциональные GPU-колонки — при наличии наших аппаратных таймстемпов (`cardmeter`/`rtstamps`); отсутствующая зона остаётся unknown, coverage считает отчёты с каждой метрикой;
  - из card-memory summary берутся **VRAM / shared GPU memory use + budgets + peak %**.
- **Адаптация:** формат нашего лога отличается от их `play.log` — нужен разбор наших строк `cardmeter` / `asking` / `memory:`. Это единственная содержательная работа.
- **Приёмка:** `python -m unittest` (их тесты адаптированы под наш формат) зелёный; на реальном логе из `out/` CSV/JSON генерируются, числа сходятся с ручным подсчётом по 2–3 окнам.
- **Флаг:** не нужен (offline-инструмент).

#### N14. `tools/measure`

- **Источник:** `larp-main/tools/measure/analyze.py` (34.5 KB), `support.py`, `test_analyze.py` (32.5 KB), `report.schema.json` (7.8 KB), `ANALYZE.md`.
- **⚠️ Важное ограничение:** скрипта захвата **`Measure-Scene.ps1` в репозитории НЕТ** (он в их PR #664). Переносится **только анализатор**. Скрипт захвата (запуск PresentMon + наш лог + summary) придётся написать самим.
- **Механизм анализатора:** читает `<tag>.summary.json` + PresentMon CSV (**v2 `TimeInMs`/`CPUStartTimeInMs`/`CPUStartTime`, v1 `TimeInSeconds`, старые форматы**) + `<tag>.log`; без usable time-колонки duration = сумма frame gaps. Вердикты: **pass(0)** / **fail(1)** (подтверждённый краш или device removal) / **inconclusive(2)** (нечитаемый summary, чёрный экран/меню, отсутствующий CSV/лог, устаревший лог, неполный тайминг, ненулевой exit PresentMon).
- **Редактирование:** usernames, абсолютные пути, hostname, e-mail, IP **вырезаются**; version-поля и хэши сохраняются. Identity-хэши (`--game`, `--save`) читают файлы локально, в отчёт идут только SHA-256.
- **Приёмка:** `python -m unittest discover -s tools/measure/tests -v` зелёный; на нашем логе + PresentMon CSV выдаёт `report.json`, валидный по `report.schema.json`, и `summary.md` без персональных данных.
- **Флаг:** не нужен.

#### N15. `tools/descriptor_locks.rs`

- **Источник:** `larp-main/tools/descriptor_locks.rs:1-120`.
- **Что создать:** `tools/descriptor_locks.rs`. Standalone: `rustc --edition 2024 -O tools/descriptor_locks.rs -o descriptor_locks.exe`. **Не нужны ни GPU, ни файлы игры.**
- **⚠️ Адаптация:** их бенчмарк подключает `#[path = "../crates/larp-gpu/src/descriptor/host/stripes.rs"] mod plan;` — **у нас этого модуля нет**. Два варианта:
  - **(а)** сначала завести наш `descriptor/host/stripes.rs` (это уже оптимизация из аудита, требует замеров) — **не наш путь**;
  - **(б)** **предпочтительно:** параметризовать бенчмарк так, чтобы mode 0 воспроизводил **наш текущий** маппинг локов, а mode 1/2 — хэш-варианты. Тогда инструмент сам по себе является новой возможностью («умеем измерять конкуренцию локов без игры»), а решение о смене маппинга принимается отдельно.
- **Параметры сохранить:** `T=8` потоков, `N=65536` операций, `S=1<<20` слотов, 5 паттернов (sequential / random / colliding strides / shared slots / mixed), 14 раундов, 2 warmup отбрасываются, `pitch = 64/size_of::<Mutex<()>>()` (cache-line padding), CSV `round,pattern,mode,elapsed_ms,contended,ops`.
- **Приёмка:** компилируется standalone, выдаёт CSV, `contended` корректно считает failed `try_lock`, сумма инкрементов равна `N*T` (их assert).
- **Флаг:** не нужен.

#### N16. Бенчмарк DirectStorage submit

- **Источник:** `larp-main/crates/larp-hle/src/modules/dstorage/submit_bench.rs` (2.4 KB) + `docs/dstorage-submit-benchmark.md` (29 строк).
- **Что создать:** `crates/victory-hle/src/modules/dstorage/submit_bench.rs` (у нас `dstorage.rs` — один файл; либо выделить подмодуль, либо положить тест в `#[cfg(test)] mod submit_bench`).
- **Наши типы уже есть** (проверено): `Scheduler` (`dstorage.rs:868`), `Lanes` (`:882`), `Lane` (`:912`), `Command` (`:1688`), `Lanes::submit` (`:1501`).
  **⚠️ Отличие:** наша `submit(&mut self, id: u64, early: bool)` принимает **дополнительный `early`** — бенчмарк нужно адаптировать (фиксировать `early` в обоих вариантах, иначе сравнение некорректно).
- **Параметры их бенчмарка (сохранить):** батчи `(1, 2000 раундов)`, `(64, 2000)`, `(4095, 300)`; `test_lanes(32<<20)`, `Lane::new(0, 4160)`, `test_req(64<<10, 0)`; **10 warmup-раундов отбрасываются**; каждый enqueue берёт свой лок, Submit — отдельный (границы локов API сохранены); очистка read-очереди в отдельной критической секции между батчами моделирует completion **без** file I/O, декомпрессии, resource-операций и планирования workers.
- **Выход:** `command_bytes`, `retained_commands`, `retained_bytes`, `vector_growth_events`, `submit_p50_ns`, `submit_p99_ns`, `mutex_hold_p50_ns`, `mutex_hold_p99_ns`. Hold-сэмпл покрывает **тело** критической секции Submit, исключая acquisition/unlock, без конкурирующих workers.
- **Честные границы (из их дока, перенести в наш):** это **scheduler-replay** замеры, **не** game FPS, **не** storage throughput, **не** конкуренция mutex при нескольких producers, **не** end-to-end streaming бенчмарк.
- **Приёмка:** `cargo test --release -p victory-hle --lib benchmark_submit_capacity_with_real_commands -- --ignored --nocapture --test-threads=1` проходит и печатает строки по всем трём батчам.
- **Флаг:** `#[ignore]`-тест, не runtime-флаг.

**Итог пакета 1:** 5 новых инструментов, **0 изменений поведения игры**, **0 влияния на кэш шейдеров**.

---

### Пакет 2 — «Диагностика без отладчика»

**Почему вторым:** тесты идут на другой машине, без отладчика и без второй GPU. Эти пункты дают имя зависшего места и причину device-removed вместо голого кода выхода. Приёмка — «срабатывает на искусственно вызванном событии», не замеры.

#### N8. Триггер «стеки всех потоков при watchdog-kill»

- **Источник:** `larp-main/crates/larp-loader/src/crash.rs:385-401`.
- **Наш target:** `crates/victory-loader/src/crash.rs` — у нас уже есть `filter()` (`:113`), `handler()` (`:469`), `report_unhandled()` (`:496`), `report()` (`:562`).
- **Что добавить (маленькое):**
  1. `fn writes_zero(record: &EXCEPTION_RECORD) -> bool` — `ExceptionCode == EXCEPTION_ACCESS_VIOLATION && NumberParameters >= 2 && ExceptionInformation[0] == 1 && ExceptionInformation[1] == 0` (запись по адресу 0);
  2. `fn stacks_at_kill() -> bool` — `VICTORY_STACKS_AT_KILL=1` **и** одноразовый `DONE: AtomicBool` (`swap(true)`);
  3. в `filter()`/`report()`: если `writes_zero && stacks_at_kill()` → позвать **наш существующий** `stacks::dump_stacks()`.
- **Контекст:** watchdog тайтла через 30 с после остановки frame-loop пишет в адрес 0 (`+0x23cf683`) и убивает процесс. Без триггера мы видим только код выхода.
- **Приёмка:** юнит-тест на `writes_zero` (граничные случаи: `NumberParameters < 2`, `[0] != 1`, `[1] != 0`, другой `ExceptionCode`); тест одноразовости `stacks_at_kill`; интеграционно — искусственный write-to-0 в тестовом потоке даёт дамп стеков ровно один раз.
- **Флаг:** `VICTORY_STACKS_AT_KILL=1` (OFF) + GUI (Diagnostics).

#### N9. Отключение watchdog'а тайтла

- **Источник:** `larp-main/apps/larp/src/run.rs:961-1000` — `struct QuietTitleWatchdog{stop: Arc<AtomicBool>, worker: Option<JoinHandle<()>>}`, `Drop` (store `Release` + `unpark` + `join`), `fn quiet_title_watchdog(base, hash)`; `larp_loader::watchdog_quit_flag(base, hash)`.
- **Наш target:** `crates/victory-loader/src/lib.rs` (новая `watchdog_quit_flag`) + `apps/victory/src/run.rs`.
- **Механизм:** тайтл сам завершает процесс, если heartbeat не менялся 30 односекундных тиков. Флаг «quit» выставляется **заново каждые полсекунды**, т.к. тайтл может сбросить его при старте. Worker — отдельный поток; `Drop` гарантирует, что он больше не трогает mapped image после возврата из `run`.
- **Зачем:** длинный сталл (stream-in, долгий driver-вызов) не превращается в «краш» — можно дождаться и снять стеки (N8). **По умолчанию OFF: с ним реальное зависание остаётся зависанием.**
- **Приёмка:** тест, что `Drop` joining'ит worker и он не пишет в image после дропа; тест повторной установки флага каждые 500 ms; что при `VICTORY_TITLE_WATCHDOG` unset/≠`0` функция возвращает `None` и ничего не делает.
- **Флаг:** `VICTORY_TITLE_WATCHDOG=0` + GUI (Diagnostics, с предупреждением).
- **Зависимость:** смысловая пара с N8 (делать вместе).

#### N7. NVIDIA Aftermath

- **Источник:** `larp-main/crates/larp-gpu/src/aftermath.rs` (17.6 KB), API version **2.27**.
- **Наш target:** новый `crates/victory-gpu/src/aftermath.rs`, feature `aftermath`.
- **Предпосылка у нас уже есть:** именование объектов — `crates/victory-gpu/src/host.rs:2542, 2550` (`SetName`). Aftermath использует имя ресурса, чтобы сказать, в каком ресурсе лежал faulting address и жив ли он.
- **Механизм:** драйвер сам ведёт запись того, где карта остановилась (вид fault'а, faulting address, ресурс, исполнявшиеся шейдеры). Библиотека **`GFSDK_Aftermath_Lib.x64.dll`** (Aftermath SDK) забирает запись как dump. Без библиотеки запись идёт только в Nsight Graphics crash-dump monitor (должен быть установлен и запущен, плюс драйверная настройка на всю машину).
- **Выход в папку:** `victory-<pid>-<date>_<time>.nv-gpudmp` (открывается Nsight Graphics), файл с тем же именем и расширением `.json` (декодированный dump, **без строк шейдеров** — для них нужен код каждого шейдера по драйверному хэшу, который не хранится), `shader-<id>.nvdbg` (драйверные line tables).
- **Поиск библиотеки:** `VICTORY_AFTERMATH_PATH`, иначе рядом с программой. **Без switch ничего не грузится.** Под Wine не работает (vkd3d-proton, не драйвер NVIDIA).
- **Какие фичи драйвера запрашивать (как у них):** resource tracking + shader debug info. **НЕ** shader error reporting (карта останавливается на чтениях, которые иначе пропускает), **НЕ** event markers (мы их не ставим), **НЕ** call stacks.
- **⚠️ Бинарники не коммитить** (правило деплоя и `larp-main/AGENTS.md` §1). DLL поставляется отдельно, как наши `D3D12\` и `bin\x64\`.
- **Приёмка:** сборка без feature — no-op; с feature и без DLL — мягкий warn и no-op; с DLL — на искусственном device-removed (или на реальном, если случится) появляется `.nv-gpudmp` + `.json`; Debug Layer не ругается.
- **Флаг:** `VICTORY_AFTERMATH=<folder>` + `VICTORY_AFTERMATH_PATH` + GUI (Diagnostics).

#### N10. Выключатель Agility runtime

- **Источник:** `larp-main/apps/larp/src/agility.rs:22-52` (`choose()`).
- **Наш target:** `apps/victory/src/agility.rs` (у нас есть `STAGED_DEFAULT=620`, `agility_version()` из `VS_FIXEDFILEINFO`, `cargo xtask agility`, но **0 хитов `VICTORY_AGILITY`**).
- **Что добавить:** `VICTORY_AGILITY=0|off|system` → запросить runtime Windows (System32 `D3D12Core.dll` по версии, которую он экспортирует).
- **Важная деталь, которую нужно сохранить:** если рядом лежит `D3D12Core.dll` **другой** версии — запрашивать **именно её**, а не 620. Запрос 620 у файла 1.618/1.614 заставляет Windows **отказаться от Direct3D 12 altogether** (`0x887E0003`). У нас автоопределение версии уже есть — нужно только добавить явный выключатель и лог причины.
- **Зачем:** отделить device-removed, связанный с Agility-runtime, от не связанного. При `=0` buffer views делаются by-element (у системного runtime нет `ID3D12Device15`).
- **Приёмка:** тест разбора `0|off|system` (и что `1`/unset не выключает); тест, что при отсутствии `D3D12\D3D12Core.dll` выбирается системный runtime; лог называет причину. **Ожидаемо и должно логироваться:** при `=0` наш SM 6.6 на Win10 перестаёт работать.
- **Флаг:** `VICTORY_AGILITY=0` + GUI (Diagnostics).

#### N11. Ручной пропуск пайплайнов по хэшу шейдера

- **Источник:** `larp-main/crates/larp-gpu/src/pipeline/make.rs:2424-2449`.
- **Наш target:** `crates/victory-gpu/src/pipeline/make.rs` (рядом с нашим `pipeline/journal.rs` авто-блеклистом).
- **Механизм:** comma-separated 16-hex-char хэши шейдеров, чьи пайплайны пропускаются. **Невалидные непустые записи игнорируются и логируются** (не падают).
- **Зачем:** ручной аналог нашего `VICTORY_PIPELINE_JOURNAL=1`. Позволяет бисектировать «один плохой шейдер» без пересборки и без ожидания авто-блеклиста.
- **Приёмка:** тест разбора (пусто / один / несколько / `0x`-префикс / мусор / пробелы); тест, что пропуск действительно не создаёт PSO и это видно в логе; что остальные пайплайны не затронуты.
- **Флаг:** `VICTORY_LEAVE_OUT=<hash1>,<hash2>` + GUI-поле.

**Итог пакета 2:** 5 пунктов, все — диагностики/предохранители, **0 влияния на производительность по построению**, **0 влияния на кэш**.

---

### Пакет 3 — «Win10 VRAM-возможности»

**Почему третьим:** это новые *возможности*, а не ускорения. Приёмка — «работает корректно и безопасно fallback'ится», а не «стало быстрее». Но именно здесь максимальная практическая ценность для нашего основного рига.

#### N1. NVAPI CPU-Visible VRAM (CVV) — **приоритет №1 всего плана**

- **Источник:** `larp-main/crates/larp-gpu/src/nvapi.rs:1-253` (весь файл, самодостаточный).
- **Наш target:** новый `crates/victory-gpu/src/nvapi.rs`; wiring в `host.rs:15844-15862` (`mapped_card_memory`) и `:15867+` (`mapped_card_buffer`); потребители — `tilepool.rs:116-187`, `shadow.rs:774, 3946`.
- **Проблема, которую решает (проверено в нашем коде):** `D3D12_FEATURE_DATA_D3D12_OPTIONS16::GPUUploadHeapSupported` требует **WDDM 3.2 (Win11 24H2)** на Ampere+ и **всегда false на Turing**. Наша `mapped_card_memory()` (`host.rs:15858`) возвращает `ok && options.GPUUploadHeapSupported.as_bool()` → **на Win10 22H2 (WDDM 2.7) + RTX 4080 Super это `false`**, и `mapped_card_buffer()` (`:15868`) сразу даёт `None`. Весь путь «буфер в VRAM, который мапит CPU» у нас на основной машине **недоступен**.
- **Механизм:** `NvAPI_D3D12_CreateHeap2` с `NV_D3D12_HEAP_FLAG_CPUVISIBLE_VIDMEM = 1` (драйвер **R465+**). Heap: `D3D12_HEAP_TYPE_CUSTOM` + `CPUPageProperty = WRITE_COMBINE` + `MemoryPoolPreference = L0` + `Flags = ALLOW_ONLY_BUFFERS` — это сохраняет UAV + `COMMON`.
- **Точные константы перенести:** `ID_INITIALIZE = 0x0150_E828`, `ID_QUERY_CPU_VISIBLE_VIDMEM = 0x2632_2BC3`, `ID_CREATE_HEAP2 = 0x924B_E9D6`; `NvHeapParams{version, nv_heap_flags}` (8 байт), `NV_HEAP_PARAMS_VER1 = 0x0001_0008` — **с `const _: () = assert!` на размер и версию** (у них есть, обязательно сохранить).
- **Загрузка:** `LoadLibraryExW(w!("nvapi64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)` + `GetProcAddress("nvapi_QueryInterface")`; module handle держится всю жизнь процесса. **При OFF DLL не грузится вовсе.**
- **Гейт:** `has_expanded_bar(total) = total > MIN_EXPANDED_BAR_BYTES (256<<20)`. Stock non-ReBAR RTX 20/30 рапортуют 200–256 MiB и **не должны** считаться ReBAR-классом.
- **Выравнивание:** `heap_size_bytes()` — вверх до `D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT` (64 KiB), минимум одна единица; `u64::MAX` → `None`.
- **Правило использования (уже зафиксировано в комментарии нашей `mapped_card_buffer`):** CPU должен **только писать**; чтение маппинга crosses the bus по нескольку байт.
- **Приёмка (функциональная, не перф):**
  1. юнит-тесты layout/version (как у них, `:219-232`);
  2. тест `has_expanded_bar` на 0 / 200 MiB / 256 MiB / 256 MiB+1 / 16 GiB;
  3. тест `heap_size_bytes` на 0 / 1 / 4096 / align / align+1 / `u64::MAX`;
  4. живой GPU-тест: при `VICTORY_CVV=1` и ReBAR heap создаётся, маппится, UAV-запись работает, Debug Layer **0 ошибок**;
  5. при отсутствии DLL / отсутствии ReBAR / не-NVIDIA — **корректный no-op**, поведение побайтово как сейчас;
  6. существующие 718 GPU-тестов не регрессировали.
- **Флаг:** `VICTORY_CVV=1` (**OFF по умолчанию**, как у них) + GUI-переключатель «применяется со следующего старта» (heap выбирается один раз при инициализации устройства).
- **Автодетект для GUI:** предлагать ON только если `VendorId == 0x10de && !GPUUploadHeapSupported && has_expanded_bar`.
- **Не трогает `victory-shader`** → кэш 25 789 цел.

#### N3. Четырёхуровневые WDDM residency-приоритеты

- **Источник:** `larp-main/crates/larp-gpu/src/residency.rs:1-331` (весь файл).
- **Наш target:** новый `crates/victory-gpu/src/residency_priority.rs` (**не** наш `residency.rs` — он занят memory-pressure/commit/pagefile); wiring в `host.rs:498-508` (`keep_on_card`).
- **Чем отличается от нашего (проверено):** наша `keep_on_card()` ставит **только `D3D12_RESIDENCY_PRIORITY_HIGH`**, и вся фича гейтится **системной RAM ≥ 24 GiB** (`host.rs:479-483`). Мы **никогда не понижаем** приоритет staging-памяти. Проверено: `PRIORITY_ELEVATED`, `RESIDENCY_PRIORITY_LOW`, `for_texture_flags` — **0 хитов** у нас.
- **Модель перенести:**
  - `Priority::Critical` = `D3D12_RESIDENCY_PRIORITY_HIGH` (`0xA001_0000`) — committed render targets, depth-stencil + depth twins, FG/sharpening surfaces, card-local buffer heaps;
  - `Priority::Elevated` = **`0x9000_0000`** (середина между `NORMAL 0x7800_0000` и `HIGH`) — committed UAV-текстуры, shader-writable card buffers, CPU-visible VRAM (в т.ч. **CVV из N1**);
  - **нетронутый `NORMAL`** — read-only streamed/sampled текстуры;
  - `Priority::Low` = `D3D12_RESIDENCY_PRIORITY_LOW` (`0x5000_0000`) — system-memory upload / read-back / shared staging heaps.
- **Классификация:** `for_texture_flags(flags)` — `0x1` (ALLOW_RENDER_TARGET) / `0x2` (ALLOW_DEPTH_STENCIL) → Critical; `0x4` (ALLOW_UNORDERED_ACCESS) → Elevated; иначе `None`.
- **Обязательные правила D3D12 (у них зафиксированы):** `SetResidencyPriority` вызывается на **committed resource** или на **владеющем `ID3D12Heap`**, **никогда на placed**. `MAXIMUM` **не используется** (не гарантирован на всех системах).
- **Отказоустойчивость:** latch `SUPPORTED: AtomicBool` — при отсутствии `ID3D12Device1` или `E_NOTIMPL`/`E_NOINTERFACE` одноразовый info-лог и полный no-op; прочие ошибки считаются в `COUNTS[3]` и логируются один раз на debug.
- **Счётчики:** `COUNTS: [AtomicU64; 4]` по тирам + failures (вывести в наш `cardmeter`/лог).
- **Отдельный вопрос корректности (не перф):** наш гейт `MIN_GB=24` смотрит на **системную RAM**, а комментарий говорит «16 GiB laptops do not lose the device when budgets tighten» — т.е. исходная причина про **VRAM/бюджет**. Это кандидат на баг в нашем коде. Решение: гейт по **VRAM**, а не по RAM, либо сохранить оба. **Это вопрос correctness, замеров не требует.**
- **Приёмка:** их тесты переносятся почти дословно — `env_flag_defaults_on_and_respects_disable_values`, `priority_ordering_stays_within_d3d12_guaranteed_range` (MINIMUM < LOW < NORMAL < ELEVATED < HIGH < MAXIMUM), `texture_flags_classify_targets_uavs_and_read_only_textures`, живой `set_residency_priority_succeeds_for_all_tiers_on_hardware` (committed DEFAULT UAV → Elevated, committed UPLOAD → Low, card `ID3D12Heap` → Critical, `COUNTS[3] == 0`).
- **Флаг:** `VICTORY_RESIDENCY_PRIORITY=0` (уже есть) + новый `VICTORY_RESIDENCY_TIERS=1` + GUI.
- **Зависимость:** после N1 (Elevated-тир для CVV).

#### N2. Байтовые offset-вьюхи (`ID3D12Device15`)

- **Источник:** `larp-main/crates/larp-gpu/src/byteviews.rs:18-45` (константы), `:69` (`by_offset(device)`), `:119` (`pub(crate) fn srv(...)`).
- **Наш target:** новый `crates/victory-gpu/src/byteviews.rs`; wiring в `crates/victory-gpu/src/descriptor/host.rs` (создание buffer SRV).
- **Проверено:** у нас **0 хитов** `TryCreateShaderResourceView` / `OPTIONS22` / `Device15`. Наш `VICTORY_ALIAS_VIEW` использует **`ID3D12Device10`** (Relaxed Format Casting) — **другой механизм**, не дубль.
- **Константы:** `DEVICE15 = GUID 0x76cff76f_1e9b_4450_8cdc_34f1af788e5b`; `OPTIONS22 = D3D12_FEATURE(65)`; `BYTE_OFFSET = D3D12_SRV_DIMENSION(12)`; `#[repr(C)] Desc` с `D3D12_BUFFER_SRV_BYTE_OFFSET`.
- **Механизм:** там, где драйвер репортит `D3D12_OPTIONS22.CreateByteOffsetViewsSupported`, **каждая** buffer-вьюха делается byte-offset'ом вместо by-element. Снимает ограничение «view ending past 4 GiB is refused».
- **Fallback:** где нет (системный runtime Win10, vkd3d-proton) — by-element, как сейчас. `VICTORY_BYTE_VIEWS=0` принудительно выключает (bisect для `0x887A0005`).
- **Приёмка:** живой GPU-тест — вьюха создаётся, шейдер читает корректные байты по смещению; тест на диапазон >4 GiB (где by-element отказывает); Debug Layer 0 ошибок; при `=0` поведение побайтово как сейчас.
- **Флаг:** `VICTORY_BYTE_VIEWS=0` + GUI (Diagnostics).
- **Зависимость:** требует Agility-runtime (у нас есть).

#### N4. Пол по свободной физической RAM

- **Источник:** `larp-main/crates/larp-gpu/src/host.rs:1179-1205` — `host_ram_floor_mb()`, `host_ram_floor_from()` (дефолт **768 MiB**, clamp `1<<26`), `host_ram_ok_for(avail, floor_mb)`.
- **Наш target:** `crates/victory-gpu/src/residency.rs` (добавить функции; у нас уже есть `memory_status()`, `available_commit()`) + гейт в `shadow.rs` на создание новых card-side shadow-копий.
- **Чем отличается от нашего (проверено):** наши `limited_host_ram()` (`residency.rs:415`) и `small_host_ram()` (`:433`) смотрят на **`ullTotalPhys`** (≤32 GiB / <24 GiB) — **статическая** классификация машины. larp гейтит **текущую свободную физическую RAM**.
- **Инцидент, который они фиксируют:** *«a run died `E_OUTOFMEMORY` with commit still showing 1,682 MB free but only 147 MB of RAM resident — commit charge is not the resource that ran out»*.
- **Правила:** `floor == 0` → всегда можно; `avail` неизвестен → считается «место есть» (unanswerable host counts as room). **Upload'ы, возвращающие host-память, не гейтятся никогда.**
- **Приёмка:** юнит-тесты `host_ram_floor_from` (unset / junk / 0 / 768 / огромное → clamp) и `host_ram_ok_for` (floor 0, avail None, avail ниже/выше пола).
- **Флаг:** `VICTORY_HOST_RAM_FLOOR_MB=768` (ON по умолчанию, как у них) + GUI-поле.

**Итог пакета 3:** 4 пункта, **0 влияния на кэш шейдеров**. Приёмка — корректность + fallback, не FPS.

---

### Пакет 4 — «Кэш пайплайнов нового поколения»

**Почему четвёртым:** новые механизмы управления кэшем. Приёмка — «кэш корректно переиспользуется / корректно инвалидируется», проверяется тестами, а не замерами FPS.

> **⚠️ Зависимость:** N18 (warm-манифест) **сильно выигрывает** от scoped-ключей шейдерного кэша (пункт **B1** аудита). Без B1 манифест будет работать, но переиспользовать меньше. **Рекомендация:** сделать B1 до N18, либо принять, что первый манифест будет одноразово пересобран.

#### N19. Hot-PSO residency `drawn-pipelines.txt`

- **Источник:** `larp-main/crates/larp-gpu/src/pipeline/created.rs:62` (`DRAWN_FILE = "drawn-pipelines.txt"`), `:157-158` (`drawn: HashSet<String>`, `fresh_drawn: Vec<String>`), `:202-209` (`note_drawn(key)`), `:365-369` (`append_drawn`, проверка `file.metadata()?.len() != self.drawn_whole` — детект внешнего изменения); `make.rs:425-480` (`parse_keep_drawn_pipelines`, `keep_drawn_pipelines_enabled`, `drawn_commit_headroom_low`, `refresh_drawn_commit_guard`, `DRAWN_LOW_COMMIT_HEADROOM_BYTES` = **4 GiB**, `DRAWN_COMMIT_LOW`/`DRAWN_COMMIT_WARNED`, `drawn_before(key)`).
- **Наш target:** `crates/victory-gpu/src/pipeline/known.rs` / `library.rs` (хранение/запись) + `pipeline/make.rs` (гейт).
- **Механизм:** записываются **только те графические пайплайны, которые реально запрашивали draw'ы** в прошлых запусках; со второго старта именно этот горячий subset держится резидентным в **системной RAM**. Append-only файл с детектом внешнего изменения. Нулевая конкуренция за локи на горячем пути.
- **Предохранители (обязательны):** retention **автоматически приостанавливается** при Windows commit headroom < 4 GiB; **отключается при `VICTORY_PRELOAD=1`**; парс `0|off|false|no` с trim (чтобы `=0 ` с пробелом из `.cmd` читался корректно).
- **Наши строительные блоки уже есть:** `available_commit()` / `commit_left()` / `commit_growth()` в `residency.rs:25-50` — переиспользовать для headroom.
- **Применимость к нашему ригу:** 64 GB RAM + 16 GB VRAM → 4 GiB commit-guard делает фичу безопасной; **VRAM она не ест**. Совместима с нашими `VICTORY_DROP_DXIL=1` и `VICTORY_LIBRARY_REBUILD`.
- **Приёмка:** тест `note_drawn` (дедупликация, `fresh_drawn`); тест `append_drawn` при внешнем изменении файла (не портит, начинает заново); тест парса флага; тест, что при headroom < 4 GiB retention приостанавливается и warn логируется **один раз**; тест, что при preload-запуске фича выключена.
- **Флаг:** `VICTORY_KEEP_DRAWN_PIPELINES=0` + GUI.

#### N18. Warm-манифест блобов

- **Источник:** `larp-main/crates/larp-gpu/src/pipeline/manifest.rs:18-66`.
- **Наш target:** новый `crates/victory-gpu/src/pipeline/manifest.rs`; wiring в `library.rs` / `known.rs` / `apps/victory/src/warm.rs`.
- **Формат (перенести точно):** файл **`warm-manifest-v1.bin`** рядом с blobs; `MAGIC = b"VICMAN01"` (8 байт) + `IDENTITY` (32 байта) + записи по **32 байта** (key пайплайна + имя blob'а, по 16 байт = 32 hex-цифры). **Torn-последняя-запись игнорируется**; при дубле key **побеждает более поздняя**. Пишется **целиком через temp + rename** тем, кто сохраняет список созданий, **только если что-то изменилось**.
- **Identity включает:** сборку, драйвер, D3D12-runtime, replacement-шейдеры, настройки трансляции и все `VICTORY_*` переменные **кроме runtime-only**.
- **`RUNTIME_ONLY` (у них 15 имён — адаптировать под наши):** `PRELOAD`, `KEEP_GRAPHICS_PIPELINES`, `KEEP_DRAWN_PIPELINES`, `KEEP_WORLD_LOAD`, `QUAD_PREWARM`, `QUAD_VARIANT_WAIT`, `PIPELINE_WAIT_MS`, `PIPELINE_HOLD_PRIORITY`, `PIPELINE_BLOBS_MEMORY_MB`, `WORKER_STACK_MB`, `LOG`, …
  **Это критично для нас:** у нас десятки runtime-флагов (`VICTORY_NARROW_*`, `VICTORY_THIN`, `VICTORY_ASK_SPREAD`, …). Если они попадут в identity, манифест будет сбрасываться при каждом A/B — и фича станет бесполезной. **Нужен наш аналог `RUNTIME_ONLY` + тест полноты** (у нас уже есть практика: `shader_cache.rs:687-706` проверяет полноту списка switches).
- **Режим `verify`:** транслировать каждый пайплайн всё равно, предупреждать о записи, чьё имя отличается, и заменять её.
- **Механизм:** на старте для пайплайна, собранного в прошлом запуске той же сборки, манифест говорит имя его blob-файла → **шейдеры не транслируются вообще**, если файл уже на диске.
- **Приёмка:** тест формата (magic, identity, record size, torn-запись, дубль key → later wins); тест атомарности записи (temp+rename); тест, что runtime-only флаг **не** сбрасывает манифест, а смена сборки/драйвера — сбрасывает; тест `verify` на расхождении имён.
- **Флаг:** `VICTORY_WARM_MANIFEST=0|verify` + GUI.

#### N20. Quad-mask варианты: не ждать / прогревать

- **Источник:** `larp-main/crates/larp-gpu/src/pipeline/make.rs:725-731`.
- **Наш target:** `crates/victory-gpu/src/pipeline/make.rs`, `pipeline/samplers.rs`.
- **Механизм:** по умолчанию draw **не ждёт** создания своего quad-mask-варианта (dithered fade-in), а рисуется базовым пайплайном, пока workers не сделают вариант. Альтернатива — ожидание на потоке тайтла **0.3–1.8 с на каждый**. `VICTORY_QUAD_PREWARM=1` дополнительно прогревает варианты всех пайплайнов, которые могут их взять.
- **Почему prewarm — opt-in:** «guessing variants caused real creations on warm starts» (их #109). Прогретые варианты держатся резидентно, но **приостанавливаются ниже 4 GiB commit headroom** (тот же guard, что в N19).
- **Приёмка:** тест, что при `QUAD_VARIANT_WAIT=0` draw не блокируется и использует базовый PSO; тест, что вариант eventually создаётся и подменяется; тест prewarm-гейта по headroom.
- **⚠️ Визуальная проверка обязательна:** несколько кадров fade-in рисуются «whole» — это осознанный компромисс. Проверить на нашей сцене, что это не даёт заметного артефакта.
- **Флаг:** `VICTORY_QUAD_VARIANT_WAIT=1` / `VICTORY_QUAD_PREWARM=1` + GUI.

#### N21. RAM-aware число pipeline-workers

- **Источник:** `larp-main/crates/larp-gpu/src/pipeline/make.rs:1935-1980` — `worker_count()`, `default_workers_for(logical, ram_gib)`, `hold_workers_for(...)`, `total_ram_gib()`.
- **Наш target:** `apps/victory/src/warm.rs` + `crates/victory-gpu/src/pipeline/make.rs`, `cores.rs`.
- **Механизм:** дефолт = 75% логических процессоров (2..24), **и 1 на логический процессор пока игра держится в меню** для первой компиляции; оба капаются объёмом RAM. Именованные режимы `low` (¼, min 1) / `medium` (½, min 2) / `high` (¾, clamp 2–24) / `max` (все, clamp 2–32) / число (clamp 1–32). Явное значение **не капается по RAM**.
- **RAM-капы:** 4 worker'а до 16 GB, 6 до 24, 12 до 32, 16 до 64, 24 выше; 8 если RAM неизвестен. Каждый worker ≈ **0.5 GB**.
- **Приоритет:** `VICTORY_PIPELINE_HOLD_PRIORITY=below|normal` — workers в menu-hold ниже normal (вариант `normal` даёт ~3% в одном замеренном паре прогонов, но конкурирует со всей системой).
- **⚠️ Наш инвариант:** наш лимит `<= 8` **процессов** в `warm.rs` введён ради **AMD-драйвера** (выбрасывает кэш при >10 процессах), а не ради RAM. **Поднять параллелизм только для NVIDIA**, сохранив `<= 8` для AMD (`is_amd()`/`old_amd()` гейт).
- **Приёмка:** юнит-тесты `default_workers_for` / `hold_workers_for` на матрице (logical × ram_gib), тест парса именованных режимов и clamp'ов, тест что AMD-гейт сохраняет лимит 8.
- **Флаг:** `VICTORY_PRELOAD_THREADS=low|medium|high|max|<n>` + `VICTORY_PIPELINE_HOLD_PRIORITY` + GUI.

#### N17. `nv-profile` (NVIDIA shader heap)

- **Источник:** `larp-main/apps/larp/src/nvprofile.rs` (16.4 KB), порт из Darner.
- **Наш target:** новый `apps/victory/src/nvprofile.rs` + CLI-подкоманда + кнопка в `apps/victory-launcher`.
- **Константы:** `SHADER_HEAP_SETTING = 0x001A_BC0F` (DWORD, размер shader heap в байтах); имя профиля `"VIctory (shader heap)"`; `SIZES_MB = [1024, 2048]`. Драйверный дефолт — **512 MiB**.
- **NvAPI status-коды для понятных ошибок:** `OK = 0`, `SETTING_NOT_FOUND = -160`, `PROFILE_NOT_FOUND = -163`, `EXECUTABLE_NOT_FOUND = -166`, **`INVALID_USER_PRIVILEGE = -137`**. Важно: вне admin-промпта NvAPI отвечает `-137`, и **в зависимости от драйвера уже на первой записи** (setting / profile / application), а не только при сохранении сессии.
- **Зачем:** это **первый recommended fix** для `0x887A0005` (`-2005270523`, Device Lost после loading screen) на NVIDIA. `--mb 1024` для 8–10 GB карт, `2048` для 16 GB+.
- **CLI:** `victory nv-profile` (показать текущее, **без Admin**), `--mb 2048|1024` (создать/обновить, **нужен Admin**), `--remove` (снять, нужен Admin).
- **Приёмка:** тест разбора аргументов; тест маппинга status-кодов в понятные сообщения (особенно `-137` → «запустите от администратора»); на реальной машине — показать/применить/снять, значение читается обратно.
- **Флаг:** не env-флаг, а CLI + кнопка GUI. **Обратимо через `--remove`.**

**Итог пакета 4:** 5 пунктов, **0 влияния на кэш шейдеров** (все работают с **pipeline**-кэшем, не с DXIL-трансляциями).

---

### Пакет 5 — «Аудио, VRAM-клапаны, FG»

#### N22. `VirtualLock` страниц APU-хипа

- **Источник:** `larp-main/crates/larp-hle/src/modules/audio.rs:63-64` (`Block::locked`), `:175-195` (вызов + освобождение), `:234-246` (`audio_lock()`, `AUDIO_LOCKED: AtomicUsize`, **`AUDIO_LOCK_CAP = 1<<30`**), `fn lock_audio_pages(ptr, size)`.
- **Наш target:** `crates/victory-hle/src/modules/audio.rs` (проверено: **0 хитов `VirtualLock` и `SetProcessWorkingSetSize`** по всему нашему дереву).
- **Механизм (важная деталь, которую легко пропустить):** одного `VirtualLock` **недостаточно** — нужно сначала **увеличить квоту working set**:
  1. проверка cap: `held + size > 1 GiB` → warn и **не лочить**;
  2. `GetProcessWorkingSetSize(process, &mut min, &mut max)`;
  3. `need = size.saturating_mul(2).max(64 << 20)`; `min += need`; `max = max.max(min) + need`;
  4. `SetProcessWorkingSetSize(process, min, max)`;
  5. `VirtualLock(ptr, size)`;
  6. при free блока — `VirtualUnlock` и вычесть из `AUDIO_LOCKED`.
- **Зачем:** в длинной сессии, где большая часть committed-памяти вытеснена в pagefile, burst новых голосов не ждёт подкачки страниц XMA-входа и кольцевых буферов и не срывает дедлайн микшера.
- **Приёмка:** тест cap-гейта (не лочит сверх 1 GiB, warn один раз); тест учёта `AUDIO_LOCKED` при alloc/free; тест что при OFF ничего не лочится; на реальной машине — длинная сессия без треска (субъективно, не замер).
- **Флаг:** `VICTORY_AUDIO_LOCK=1` (**opt-in**, как у них) + GUI.

#### N5. Потолок кэша неиспользуемых mip'ов

- **Источник:** `larp-main/crates/larp-gpu/src/mips.rs:1690-1720` + `kept_limit(target, cap)` / `kept_cap()` / `parse_kept_cap()`.
- **Наш target:** `crates/victory-gpu/src/texture.rs`, `texback.rs`, `resource.rs` (`let_go_idle`).
- **Формула (перенести точно):** при отсутствии override — **`(target / 24).clamp(128 MiB, 512 MiB)`**, где `target` — бюджет карты. `parse_kept_cap`: `mb.min(1<<20) << 20` (т.е. до 1 TiB). `0` отключает кэш. Если система не репортит бюджет — `kept_limit(None, cap)`.
- **Эвикшен:** `drop_oldest(frame)` пока `free < asked`, где `asked = used + reserve − target`, `free = heaps − taken + going`.
- **Зачем:** у нас потолок кэша mip'ов не привязан к бюджету карты. На 16 GB VRAM это прямой рычаг против заполнения.
- **Приёмка:** юнит-тесты `kept_limit` на матрице (cap задан / не задан × target задан / не задан), `parse_kept_cap` (unset / junk / 0 / 128 / 512 / огромное); тест что эвикшен освобождает oldest-first и останавливается при достижении `asked`.
- **Флаг:** `VICTORY_KEPT_MIPS_MB=<n>` + GUI.

#### N6. Уровни детализации streamed-текстур

- **Источник:** `larp-main/crates/larp-game/src/settings.rs:432-441` (`texture_detail`, `Target::TextureDetail`, choices `full`/`1 level down`/`2 levels down`, `When::Now` — **живой** переключатель).
- **Наш target:** `crates/victory-gpu/src/resource.rs` (`want_level`) + `apps/victory-launcher`.
- **Механизм:** streamed-текстуры на 1–2 уровня грубее, чем просит тайтл, **на всех дистанциях**, а не только вдали. Их формулировка: «each level down takes about **three quarters** off the nearest textures' memory on the card».
- **Зачем:** аварийный клапан для карты, чья память заполняется. Наш `VICTORY_SMALL_WHEN_FULL=1` (256 KiB mip-tail) — **реактивный**, это **проактивный**.
- **⚠️ Визуальный компромисс:** текстуры грубее. Строго opt-in, по умолчанию `full`.
- **Приёмка:** тест, что `want_level` возвращает уровень на N грубее при N=1/2 и не меняется при 0; тест clamp (не ниже 0); что переключатель живой (`When::Now`) и не требует рестарта.
- **Флаг:** `VICTORY_TEXTURE_DETAIL=0|1|2` + GUI-слайдер **с предупреждением о картинке**.

#### N23. FG-пейсинг от готовности кадра GPU

- **Источник:** `larp-main/crates/larp-gpu/src/dlssfg.rs:2369-2392` — `pace_from_made()` (ON unless `0`), `clamp_step(step)` = `step.clamp(4 ms, 160 ms)`, **`anchor_wait_cap(interval, each)`** = `interval/(each+1)` минус `margin = min(1 ms, slot/4)`.
- **Наш target:** `crates/victory-gpu/src/streamline.rs`, `streamline/plan.rs`, `streamline/gate.rs`.
- **Механизм:** шаги между показанными кадрами отсчитываются **от момента, когда GPU сделал первый сгенерированный кадр**, а не от present'а тайтла. Раньше сгенерированный кадр доходил до экрана на GPU-время генерации позже, а собственный кадр тайтла держал свой слот → **интервалы чередовались короткими и длинными (judder при чётном множителе)**.
- **Cap anchor'а:** сдвиг ограничен `interval/(each+1)` минус небольшой margin, чтобы `Kept` **строго опережал** следующий present тайтла при 2x, 3x, 4x.
- **Зачем:** прямо релевантно нашему **DLSS 3 FG 2x на 4080 Super**. Это исправление **логики пейсинга**, а не оптимизация производительности — приёмка функциональная.
- **Приёмка:** юнит-тесты `clamp_step` (границы 4/160 ms, NaN/отрицательные), `anchor_wait_cap` (при each=1/2/3/5 `Kept` строго ahead of next present); тест что при `=0` поведение как сейчас; визуальная проверка ровности pacing при 2x (субъективно / по логу интервалов, не по FPS).
- **Флаг:** `VICTORY_FG_PACE_MADE=0` для отката (ON по умолчанию, как у них) + GUI.
- **Совместимость:** проверить стыковку с нашими `VICTORY_FRAMEGEN_SNAPSHOT`, `FRAMEGEN_RESERVE_MB`, `VICTORY_FRAMEGEN_MIN_FPS` (`gate.rs`), `VICTORY_FRAMEGEN_HUDLESS`.

**Итог пакета 5:** 4 пункта, **0 влияния на кэш шейдеров**.

---

### Пакет 6 — «Сборка»

#### N24. Ограниченный параллельный пул компиляции HLSL (largest-first)

- **Источник:** `larp-main/apps/larp/build.rs:169-180` (`parallel_jobs()`, `LARP_DXC_JOBS`), `:189` (`cargo:rerun-if-env-changed`), `:291-293` (сортировка **largest-first**: `jobs.sort_by_cached_key(|(from, ..)| Reverse(metadata(from).map_or(0, |m| m.len())))`), `:313` (`compile_failed.sort_by_key(|(index, _)| *index)` — **детерминированный порядок ошибок**).
- **Наш target:** `crates/victory-gpu/build.rs`, функция `precompile()` (строки ~75-96).
- **Что у нас сейчас (проверено):** `precompile()` идёт **последовательным циклом** `for (i, (source, entry, target)) in shader_sources::forms().into_iter().enumerate()` и вызывает `compile()`, который использует **`D3DCompile` (FXC)**, а не dxc. Никакого пула нет (`parallel_jobs` / `DXC_JOBS` — 0 хитов).
- **Что перенести (идею, не их dxc-код):**
  1. **ограниченный пул** worker'ов: `VICTORY_DXC_JOBS=<1..16>`, дефолт `min(cores, 4)`;
  2. **largest-first** сортировка заданий по размеру источника — длинные задания стартуют первыми, хвост не торчит;
  3. **детерминированный порядок ошибок** (сортировка по индексу, а не по порядку завершения) — иначе лог сборки nondeterministic;
  4. `cargo:rerun-if-env-changed=VICTORY_DXC_JOBS`.
- **Обоснование cap'а:** у них каждый `dxc` пик ≈ **260 MB** на largest (3 MiB) source и ≈110 MB на остальных → дефолт 4 держит пик ≈1 GB. У нас `D3DCompile` легче, но принцип тот же: **cap по числу ядер + учёт пика RAM**.
- **Приёмка:** `precompiled.rs` **побайтово идентичен** последовательной версии (это главный критерий — параллелизм не должен менять результат); порядок ошибок детерминирован; сборка с `=1` и `=16` даёт тот же результат; время сборки уменьшается (это единственный «замер», но он про сборку, не про игру, и не требует A/B на GPU).
- **Флаг:** `VICTORY_DXC_JOBS` (build-time env, не runtime). GUI не нужен.
- **Не трогает `victory-shader`** → кэш цел.

---

### Пакет 7 — «Шейдерные диагностики» (требуют правки `victory-shader`)

> **⚠️ Единственный пакет, влияющий на кэш 25 789 шейдеров.** Делать **последним** и **только после B1** (scoped-ключи кэша, аудит), иначе придётся одноразово прогреть весь кэш на 4080 Super.

#### N25. Loop report

- **Источник:** `larp-main/crates/larp-gpu/src/loopreport.rs` (4.4 KB) + `larp-shader/src/lib.rs:134` (`LARP_SHADER_LOOP_LIMIT` в `SWITCHES`); описание `docs/environment-variables.md:155-156`.
- **Наш target:** новый `crates/victory-gpu/src/loopreport.rs` + `crates/victory-shader/src/emit/` (`loop_report`, `loop_report_slot`, `LOOP_REPORT_ENTRIES`).
- **Механизм:** дефолтные лимиты итераций **128 pixel / 256 vertex+mesh / 4096 compute**; diagnostics-сборка может переопределить (`VICTORY_SHADER_LOOP_LIMIT`, decimal или `0x` hex; `0`/`1048576`/невалидное → stage defaults). Трансляция, сделанная с switch'ем, сохраняет **хэш программы и console-offset заголовка цикла** в буфер, который каждый view heap показывает в одном слоте. Буфер в **CPU-mapped** памяти; 4 dword'а на запись. `report` печатает каждый цикл **при первом обнаружении записи** и очищает прочитанное, так что запись, общая для двух циклов, показывает оба по очереди.
- **Зачем:** диагностика «почему шейдер считается вечно / почему TDR». Дополнение к нашему `lower/trips.rs` (освобождение constant-trip циклов от лимита): trips снимает лимит там, где trip-count известен, а loop-report показывает, где он всё ещё сработал.
- **⚠️ Оба switch'а обязаны быть в ключе кэша.** У нас `KEYED` уже 54 элемента (`shader_cache.rs:74`) — добавить два, иначе получим stale-трансляции.
- **Приёмка:** тест парса лимитов (decimal/hex/0/1048576/junk → stage defaults); тест что запись содержит hash+offset и очищается после чтения; тест что общая запись показывает оба цикла; **тест что оба switch'а в `KEYED`** (у нас уже есть проверка полноты, `shader_cache.rs:687-706`).
- **Флаг:** `VICTORY_SHADER_LOOP_LIMIT`, `VICTORY_LOOP_REPORT=1` + GUI (Diagnostics).

#### N26. Mesh edge flags

- **Источник:** `larp-main/crates/larp-shader/src/lib.rs:133` (`LARP_MESH_EDGE_FLAGS` в `SWITCHES`); `docs/environment-variables.md:157`.
- **Наш target:** `crates/victory-shader/src/emit/mesh_link.rs`, `emit/lower.rs` (чтение primitive corner).
- **Механизм:** по умолчанию все **10 бит** primitive corner — индекс вершины; при `=1` читаются **9 бит индекса + edge flag**.
- **Зачем:** корректность mesh-шейдеров с edge flags (артефакты на кромках). **Брать только при подтверждённом артефакте** — иначе это правка транслятора без доказанной необходимости.
- **⚠️ В ключе кэша.**
- **Приёмка:** тест разбора 10-битного и 9-бит+flag вариантов на граничных индексах (511/512/1023); тест что switch в `KEYED`.
- **Флаг:** `VICTORY_MESH_EDGE_FLAGS=1` + GUI (Diagnostics).

---

## 3. Очерёдность и треки (непересекающиеся по файлам)

| Трек | Пункты | Файлы (наши) | Пересечения |
|---|---|---|---|
| **T-A «Инструменты»** | N12, N13, N14, N15, N16 | **новые** `crates/victory-tracy/`, `tools/frame-report/`, `tools/measure/`, `tools/descriptor_locks.rs`, `crates/victory-hle/src/modules/dstorage/submit_bench.rs`; корневой `Cargo.toml` (member + profile) | `Cargo.toml` делит с T-F → сериализовать |
| **T-B «Диагностика»** | N8, N9, N10, N7 | `crates/victory-loader/src/{crash,lib}.rs`, `apps/victory/src/{agility,run}.rs`, **новый** `crates/victory-gpu/src/aftermath.rs` | `run.rs` делит с T-D (N9 `QuietTitleWatchdog` vs N21 workers) → сериализовать |
| **T-C «Win10 VRAM»** | N1, N3, N2, N4 | **новые** `crates/victory-gpu/src/{nvapi,residency_priority,byteviews}.rs`; `host.rs` (регионы `:459-511`, `:15844-15900`), `residency.rs`, `tilepool.rs`, `shadow.rs`, `descriptor/host.rs` (создание buffer SRV) | `host.rs`/`shadow.rs`/`descriptor/host.rs` — **не делит ни с кем в этом плане** (оптимизации горячих путей сюда не входят) |
| **T-D «Кэш пайплайнов»** | N19, N18, N20, N21, N17, **N11** | `crates/victory-gpu/src/pipeline/{known,library,make}.rs`, **новый** `pipeline/manifest.rs`, `apps/victory/src/warm.rs`, **новый** `apps/victory/src/nvprofile.rs`, `apps/victory/src/main.rs` (CLI) | N11 (`leave_out`) живёт в `pipeline/make.rs` → **отдан в T-D**, чтобы T-B не трогал этот файл |
| **T-E «Аудио / VRAM-клапаны / FG»** | N22, N5, N6, N23 | `crates/victory-hle/src/modules/audio.rs`, `crates/victory-gpu/src/{texture,texback,resource}.rs`, `streamline.rs` + `streamline/{plan,gate}.rs` | `resource.rs` может делить с T-C (N2 wiring) → T-C берёт только `descriptor/host.rs`, T-E — `resource.rs` |
| **T-F «Сборка»** | N24 | `crates/victory-gpu/build.rs` | **не делит ни с кем** (B1 из аудита трогает `build.rs`, но B1 в этот план не входит) |
| **T-G «Шейдерные диагностики»** | N25, N26 | `crates/victory-shader/src/emit/*`, `lib.rs`, **новый** `crates/victory-gpu/src/loopreport.rs`, `shader_cache.rs` (`KEYED`) | **блокируется B1** (аудит). Делать последним |
| **T-H «GUI»** | все флаги | `apps/victory-launcher/src/{config,ui,runner}.rs` | **финальный проход одним коммитом**, чтобы не было 8 конфликтов в `ui.rs` |

### Практическая очерёдность

1. **Спринт 1 (параллельно):** **T-A** (инструменты) + **T-F** (сборка) + **T-C** (Win10 VRAM).
   *Почему:* полностью disjoint. T-A даёт наблюдаемость без GPU/игры; T-F ускоряет все последующие сборки; T-C — максимальная практическая ценность для основного рига.
2. **Спринт 2 (параллельно):** **T-B** (диагностика, без N11) + **T-E** (аудио/клапаны/FG).
3. **Спринт 3:** **T-D** (кэш пайплайнов, включая N11).
   *Почему после T-B:* оба трогают `pipeline/make.rs` и `apps/victory/src/run.rs`.
   *Опционально перед N18:* сделать **B1** из аудита (scoped-ключи) — тогда манифест переиспользует больше.
4. **Спринт 4:** **T-H** (GUI, все флаги одним коммитом).
5. **Отдельная веха (после B1):** **T-G** (N25, N26).

---

## 4. Общие критерии приёмки (функциональные, не перф)

Для **каждого** пункта:

1. `cargo clippy --workspace --tests -- -D warnings` и `--all-features --tests -- -D warnings` — **0 предупреждений**.
2. `cargo test --workspace` — все существующие тесты зелёные (наши текущие: victory 26, formats 69, hle 224, launcher 7, loader 78, pipeline 15 = **419**; gpu **718**; shader **484**).
3. Живые GPU-тесты с `VICTORY_D3D12_DEBUG=1 --test-threads=1` — **0 ошибок D3D12 Debug Layer**.
4. **Новый юнит-тест на каждый добавленный крайний случай** (правило `larp-main/AGENTS.md` §3 и наша практика).
5. **Корректный fallback:** при отсутствии DLL / фичи / поддержки драйвером — мягкий warn/no-op, поведение **побайтово как сейчас**.
6. **Флаг отката** для каждого runtime-изменения + переключатель в GUI (кроме build-time и offline-инструментов).
7. **Кэш шейдеров не затронут** для всех пакетов 1–6 (проверяется: `git diff --stat crates/victory-shader` пуст).
8. Деплой: `verify_deploy.py` (PE/экспорты/манифест/CRLF), `D3D12\D3D12Core.dll` рядом с exe, `subsys=3`+`agility=True` для игровых бинарников, `subsys=2`+`comctl6=True` для лаунчера.
9. **PowerShell 5.1:** никаких `&&`; кодировка **UTF-8 без BOM**.
10. **Бинарники не коммитить** (`GFSDK_Aftermath_Lib.x64.dll`, `nvapi64.dll` — системная, SDL3 и т.п.).

### Инварианты, которые этот план НЕ трогает (проверить после каждого пакета)

- `MAX_VIEW_BUCKETS = 4`, `SPREAD_CHUNK = 64 MiB`, `VICTORY_UNDER_THREADS = 8` в `watch.rs`;
- Enhanced Narrow Barriers (`VICTORY_NARROW_*` + `BarScratch` TLS);
- `ListViews` (65 536) + per-texture `HostTexture::view_gen` + `SharedTables` (`RwLock`) + `raw_view_cached_gpu` + lock-free `kept_raw`;
- `CARD_COMPARE_BATCH` + Copy Engine `sync_bake` (`ahead::drain()`);
- динамический Agility SDK 620 (`apps/victory/src/agility.rs`) — **N10 добавляет выключатель, но не меняет дефолт**;
- нативный Rust Win32 GUI-лаунчер;
- встроенные таблицы BCPack и встроенные патчи в `victory-game`/`victory-loader`;
- слоты `249/250/251` и `USER_PIXEL_MASK=0x108`, `USER_GROUPS_X=0x109`, `USER_GROUPS_Y=0x10a` — **пакеты 1–6 их не касаются**; пакет 7 (N25/N26) новых слотов не вводит.

---

## 5. Сводка

| Пакет | Пункты | Новых файлов | Трогает `victory-shader` | Требует замеров FPS/ms |
|---|---|---|---|---|
| 1. Инструменты наблюдения | N12–N16 (5) | 5 | нет | **нет** |
| 2. Диагностика без отладчика | N7–N11 (5) | 1 | нет | **нет** |
| 3. Win10 VRAM-возможности | N1–N4 (4) | 3 | нет | **нет** |
| 4. Кэш пайплайнов | N17–N21 (5) | 2 | нет | **нет** |
| 5. Аудио / клапаны / FG | N5, N6, N22, N23 (4) | 0 | нет | **нет** |
| 6. Сборка | N24 (1) | 0 | нет | **нет** (только время сборки) |
| 7. Шейдерные диагностики | N25, N26 (2) | 1 | **да** | **нет**, но **инвалидирует кэш** → после B1 |
| **Итого** | **26** | **12** | **2 из 26** | **0 из 26** |

**Ключевой вывод:** 24 из 26 пунктов **не требуют ни замеров производительности, ни сравнения с нашей реализацией, ни правки `crates/victory-shader`**. Они добавляются как новые возможности и принимаются по функциональным тестам. Единственные два исключения (N25, N26) — диагностики транслятора, и их стоит делать только после scoped-ключей кэша (B1 из аудита).
