# R2 — draw / PSO-wait: A7 fast-heap-tables, B4 pipeline-wait-budget

- **Дата:** 2026-12-09. Изучал координатор в основной сессии (субагент упал в квоту провайдера).
- **База:** наша `windows10` HEAD `20f98d4` (с внедрёнными N1–N24), `larp-main/` read-only.
- **Метод:** чтение обоих реализаций целиком по горячим путям; номера строк — текущий диск.

## 1. Резюме вердиктов

| Фича | Вердикт | Брать? | Обоснование (кратко) |
|---|---|---|---|
| A7 `LARP_FAST_HEAP_TABLES` | **EQUIVALENT / OURS-BETTER** | **SKIP** | Наш `sync_meta_cache` уже кэширует по `(list, reset_gen, heaps[0])`; наш `tbl_hit`-путь богаче (TLS-слова, RecordHash, `fresh_tables`, `SharedTables`, `TABLE_DEDUPE`). Срез `view_shifts` непереносим: `SLOT_SHIFTS`/`shifts_gpu` в нашем трансляторе отсутствуют (0 хитов). |
| B4 `LARP_PIPELINE_WAIT_MS` + lasting | **OURS-BETTER** | **SKIP** | У нас уже есть: opt-in бюджет (`VICTORY_PIPELINE_WAIT_MS`, дефолт 500 мс), lasting-классификация (`compute_waits` ON = все compute ждут сколько нужно; `scene_input`/`required_initialization`/`screen_pass` → 10 с), `wait_all` ON (все graphics ждут как screen), held-guard 20 с < watchdog 30 с, inline-компиляция на ожидающем потоке для `required_initialization`. Дефолты строже, чем у larp без heartbeat. |

**Итог трека: ни одна фича не переносится.** Аудит в этих двух пунктах переоценил дельту (писался до внедрения N19/N20 и без чтения нашего `sync_meta_cache`/`compute_waits`).

## 2. A7 — fast heap tables

### Механизм larp
- `larp-main/crates/larp-gpu/src/draw.rs:438-440` — поле `heap_tables: [(u64, [u64; N], u64); 2]`: кэш `(list_id, heaps, gpu)` для `heap_buffers` ([0]) и `view_shifts` ([1]).
- `:3708-3713` `fast_heap_tables()` — флаг `LARP_FAST_HEAP_TABLES=0` выключает раннюю проверку (дефолт ON).
- `:3719-3748` `view_shifts()`: ранний выход по `heap_tables[1] == (id, heaps, gpu)`; иначе ищет первый не-sampler хип из **всех** `self.heaps`, берёт `host.shifts_gpu()` (таблица raw-view shifts по host-слоту, `SLOT_SHIFTS=253`), `list.first_use(buffer)` + `list.keep(buffer)`.
- `:3761-3803` `heap_buffers()`: тот же ранний выход по `heap_tables[0]`; sweep один раз на список (`first_use(ONCE)`) и один раз на кадр (`FRAME.swap`); инкрементальный проход `HEAP_PICKS` по изменениям (`buffer_changes`, `ended_in`, `stage::changes_in`).

### Наша реализация
- `crates/victory-gpu/src/draw.rs:3130-3139` `sync_meta_cache()`: ключ `(ptr(list), list.reset_gen(), self.heaps[0])`; при смене сбрасывает `host_strides_gpu` / `host_table_strides_gpu` / `host_addresses_gpu`. **Это и есть кэш по (list, heaps)** — с более точной инвалидацией, чем у larp: `reset_gen` ловит переиспользование списка после reset (у larp ключ `list.id()` стабилен на объект).
- `:3152-3230` `heap_buffers()`: ранний выход `host_strides_gpu != 0` сразу после `sync_meta_cache` — O(1), без локов и глобальных структур, ровно как у larp. Sweep один раз на список (`first_use(gpu|1)`) и один раз на кадр (`host.buffer_frame.swap`). Проход `heap_buffer_pass` + отдельный текстурный проход с aside-воркером (`heap_tex_aside`, `wake_heap_tex_worker`) — у larp текстурного среза в этом пути нет.
- `:3235+` `heap_strides()` — наш аналог «только таблица, без sweep» (`host_table_strides_gpu`, тег `|2`).
- `tbl_hit` (наше узкое место 37.1 мс) измеряется **не** в `heap_buffers`, а в per-draw пути снапшотов дескрипторных таблиц: `draw.rs:5357-5622` `tables_with_extents()`. Там уже есть: TLS `TABLE_WORDS` (слова читаются один раз), `RecordHash` контент-ключ `(table, n, hash)`, `fresh_tables` HashMap (1 lookup на hit), `SharedTables::find` (reuse между списками кадра), `VICTORY_TABLE_DEDUPE` ( identical records по другому адресу того же хипа). **У larp в этом пути ничего подобного нет** — его `fast_heap_tables` кэширует только адрес таблицы strides, а не per-draw обход записей.
- `shifts_gpu` / `view_shifts` / `SLOT_SHIFTS`: **0 хитов** по всему нашему дереву. Таблица raw-view shifts — часть интерфейса транслятора larp (`SLOT_SHIFTS=253`, коллидирует с нашим `SLOT_FAULTS=u253`, см. C1 аудита). Перенос потребовал бы правки `victory-shader` (FULL-инвалидация) и нового слота — вне смысла A7.

### Вердикт
**EQUIVALENT по кэшу heap-pass, OURS-BETTER по per-draw таблицам, SKIP по view_shifts.** Переносить нечего: ранний выход у нас уже есть и инвалидируется точнее; утверждение аудита «нет кэша по ключу (list.id(), heaps)” не подтвердилось на текущем диске (`sync_meta_cache`).

## 3. B4 — pipeline wait budget + lasting

### Механизм larp
- `larp-main/crates/larp-gpu/src/pipeline/make.rs:733-752` `parse_wait_budget`/`pipeline_wait_budget`: **opt-in** `LARP_PIPELINE_WAIT_MS=<ms>` для non-lasting graphics; unset/0 → дефолтный путь.
- `:311-314` `lasting()` = `computes()` (все compute) || любой шейдер в `BAKE_PIXEL_SHADERS`. Комментарий: результаты dispatch читаются поздними проходами/кадрами; bake рисует кожу персонажей один раз при загрузке.
- `:760-767` комментарий-урок: два холодных запуска дропнули first-frame работу (пряди волос, кэши неба/света) — картинка была неправильной **минутами**; тёплый запуск той же сборки дропнул почти ничего.
- `:768-788` `waits_for_all()`: ждать ВСЕ пайплайны сколько угодно, **только если известен heartbeat watchdog'а тайтла** (`HEARTBEAT != 0`, `feed_watchdog_at` из loader + feeder-поток). Иначе — бюджет + `wait_lasting`.
- `:1177-1228` `wait_lasting`: банкованный бюджет `LASTING_BANK` с пополнением 1/4 скорости, per-frame `LASTING_FRAME`; graphics lasting компилируется **на ожидающем потоке** (`claim(p)` + `make_here(p)`), compute — `until_made`.
- `:696-713` `budgeted_wait`: `lasting → DefaultPath`; quad-variant skip (уже внедрён у нас как N20); `!dropped_once → Wait(d)`.

### Наша реализация (текущий диск, после N19/N20/N21)
- `crates/victory-gpu/src/pipeline/make.rs:668-678` `wait_budget()`: `VICTORY_PIPELINE_WAIT_MS`, дефолт **500 мс** на кадр по всем потокам (`shared_budget` :1109-1112, `VICTORY_PIPELINE_WAIT_SHARED=0` → per-thread).
- `:682-688` `screen_budget()`: `VICTORY_SCREEN_WAIT_MS`, дефолт **10 с** для passes over the screen.
- `:695-698` `wait_all()`: `VICTORY_PIPELINE_WAIT_ALL` **ON по умолчанию** — каждый graphics draw ждёт как screen (10 с), а не дропается после 0.5 с бюджета. Это сильнее дефолта larp (у larp wait-all только при известном heartbeat).
- `:721-752` `held_limit`/`held_room`: `VICTORY_HELD_FRAME_MS`, дефолт **20 с** при wait_all — ожидания останавливаются, если кадр держится дольше (под 30-с watchdog тайтла). Аналог защиты, которую larp решает feeder'ом watchdog'а; у нас additionally есть N9 `VICTORY_TITLE_WATCHDOG=0`.
- `:888-891` `compute_waits()`: `VICTORY_PIPELINE_COMPUTE_WAIT` **ON по умолчанию** — dispatch ждёт compute-пайплайн **сколько нужно**, вне бюджета кадра. Это в точности семантика larp `lasting() = computes()`, но без банка (наш per-frame бюджет сбрасывается каждый кадр, lasting-работа гарантированно завершается за несколько кадров).
- `:437-449` `scene_input()`: 6 подтверждённых хэшей first-scene producers + `BAKE_PIXEL_SHADERS` → `screen=true` (:495-497) → 10-с бюджет + **старт компиляции при создании** (`start(p, REQUESTED)` :1101-1104). Аналог larp-классификации bake/scene, плюс ранний старт.
- `:115-117` `required_initialization()` = `CS_ComputeBlendshapeMappings` (head mappings, читаются поздним скиннингом): `ready()` :847-849 → `p.make()` — **ждать воркера или компилировать прямо здесь, на ожидающем потоке**. Это наш `make_here`-эквивалент для критичной инициализации.
- `:1137-1199` `wait_with`: три раздельных банка `SPENT[3]` (draw/screen/compute), учёт `left`/`waited` с возвратом неиспользованного, quad-skip (N20), tracy-зона, diagnostics-счётчик `PipelineWaitUs`.
- `:826-883` `ready()`: лог «requested pipeline still compiling after its wait budget; its draw or dispatch cannot run» — дроп виден в логе.

### Вердикт
**OURS-BETTER → SKIP.** Все элементы B4 у нас есть, дефолты защищают lasting-работу строже (compute ждут всегда; graphics ждут 10 с при wait_all ON; scene/bake стартуют при создании; blendshape mappings компилируются inline). Уникальные у larp — банкованный `LASTING_BANK` и `dropped_once` — это альтернативный тюнинг без доказательства превосходства; heartbeat-feeder заменён у нас held-guard'ом + N9. Перенос создал бы риск регрессии «исчезающие волосы» ради дублирования.

## 4. Что это значит для плана внедрения
- Трек R2 **не добавляет коммитов**. Оба пункта аудита закрыть как «уже покрыто, наша реализация лучше/эквивалентна».
- Для аудита: поправить A7 (наш `sync_meta_cache` — кэш по (list, heaps) уже есть; `tbl_hit` живёт в `tables_with_extents`, не в `heap_buffers`) и B4 (у нас есть `compute_waits`/`wait_all`/`scene_input` — дельта только в тюнинге банка).
- Файлы не тронуты; кэш шейдеров цел.
