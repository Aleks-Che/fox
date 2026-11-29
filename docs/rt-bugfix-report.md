# Отчёт об исправлении багов Ray Tracing на Windows 10 + NVIDIA RTX 5090

**Среда:** Windows 10 Pro 22H2, NVIDIA GeForce RTX 5090 (SM 12.0 Blackwell, Wave32, Independent Thread Scheduling), D3D12 Agility SDK 620 (SM 6.6), разрешение `2560×1440`, полный RT (`VICTORY_BVH_BUILDER=1`, 0 пропущенных шейдеров).

---

## 1. Баг #1: горизонтальная полоса `16×16` и шлейф прошлого кадра в комнате Люсии

### Что происходило
В закрытой комнате допроса Люсии (и на планах Люсии, и на планах соцработника) экран делился рваной горизонтальной границей из блоков `16×16` пикселей:
* на планах Люсии — на высоте `y ≈ 58–62%`;
* на планах соцработника — на высоте `y ≈ 72%`.

Ниже этой границы в диффузном GI-буфере оставался пиксельно-чёткий «замороженный» кадр с предыдущего ракурса камеры (кардиган, плечо, принтер и растение соцработника поверх шеи Люсии и нижней части экрана; и наоборот — комбинезон и рука Люсии поверх груди и принтера соцработника). В уличной сцене на лодке артефакт не проявлялся.

### Первопричина
* Живые дампы UAV-ресурсов GI-цепочки показали, что пробы (`ScreenProbes_Inject`, `ScreenProbes_SpatialFilter`), буфер глубины и каустика/SSS чистые по всему экрану, а обрыв с прошлым кадром возникает в полноэкранном `2560×1440` диффузном GI-буфере, который заполняет `indirect_diffuse_lighting:CS_FinalGather_*` через `ExecuteIndirect`.
* Классификатор `tiled_lighting:CS_MaterialTilesInitial_62659891` добавляет по **8** групп `(8, 4, 1)` на каждый непрозрачный тайл `16×16` в аргументы `ScreenTilesArgs` через `InterlockedAdd`. При `2560×1440` (`160×90 = 14 400` тайлов) полный кадр без неба требует до **`115 200`** групп по X.
* В [crates/victory-gpu/src/indirect.rs](../crates/victory-gpu/src/indirect.rs) собственный clamp-шейдер `victory-gpu` (`widest()`) поднимал лимит `ThreadGroupCountX` с `65 535` до `2^20` **только для AMD (`VendorId == 0x1002`)**, а на всех остальных GPU, включая NVIDIA (`0x10DE`), принудительно резал `ExecuteIndirect` compute-диспатч до **`65 535` групп**.
* На лодке ~40–50% кадра занимает небо (для него тайлы GI не добавляются), поэтому счётчик групп оставался `< 65 535`. В закрытой комнате неба нет — счётчик доходил до `90 000–105 000`, и все тайлы после `65 535 / 8 ≈ 8 191`-го (`y ≈ 58–72%` в зависимости от распределения по бинам) вообще не запускали `CS_FinalGather`, сохраняя старые данные прошлого плана. «Лесенка» по границе возникала из-за нелинейного порядка конкурентного `InterlockedAdd` между SM.

### Исправление
* В [crates/victory-gpu/src/indirect.rs](../crates/victory-gpu/src/indirect.rs) добавлена проверка `wide_indirect(device)` для AMD (`0x1002`) и NVIDIA (`0x10DE`), используемая в `make_from()` для обоих clamp-шейдеров (`SOURCE` и `batch::SOURCE`).
* Функция `amd(device)` оставлена строго AMD-специфичной (`0x1002`), чтобы не затронуть флаг `set_host_rdna` в `host.rs`. Переключатель отката `VICTORY_INDIRECT_WIDE=0` сохранён.
* Расширен аппаратный тест `indirect::tests::card_runs_wide_indirect_dispatches`: проверено выполнение всех групп без пропусков и дубликатов на живой RTX 5090 (`0x10de`) для `67 440`, `115 200`, `2^20` и точной конфигурации `CS_FinalGather` (`numthreads(8, 4, 1)` × `115 200` групп = `3 686 400` потоков).

---

## 2. Баг #2: чёрные экранные квадраты `16×16` на тенях, деревьях, краях и под водой

### Что происходило
В сценах с RT-тенями (особенно на лодке: кроны деревьев, силуэты персонажей и борта лодки, поверхность воды и дно под водой) появлялись резкие чёрные/тёмные блоки размером `16×16` пикселей в экранном пространстве.

### Первопричина
* При понижении RDNA2-шейдеров в DXIL для циклов с обратным переходом `LaneExit::Jump` компилятор добавлял синтетическое ребро выхода по лимиту итераций из latch-блока цикла в общий `abort_block` с инструкцией `ret void`.
* Добавление `ret void` изнутри тела/latch цикла ломает пост-доминирование всего кода после цикла. На архитектуре NVIDIA SM 7.0+ (Independent Thread Scheduling, включая RTX 5090 SM 12.0) разошедшийся внутри цикла варп (32 потока) не обязан реконвергировать после выхода из цикла и может оставаться расщеплённым на последующих `WaveActive*` и `dx.op.barrier`.
* В шейдерах классификации тайлов теней / обработки глубины и Wave64-in-Wave32 обменах через LDS это приводило к рассинхронизации редукций по тайлам `16×16` и ошибочной классификации тайлов (полностью чёрные `16×16` блоки).

### Исправление
* В [crates/victory-shader/src/emit/lower.rs](../crates/victory-shader/src/emit/lower.rs) добавлен анализ естественных циклов `plan_jump_loop_guards()`: вместо ветвления в `abort_block` (`ret void`) лимит итераций встраивается непосредственно в штатные выходные переходы цикла, сохраняя пост-доминирование и гарантированную реконвергенцию варпа на NVIDIA ITS.
* Уточнена генерация барьеров/встреч половин Wave64 (`reached_by_group_at`, `order_waves_at`) и отслеживание перенаправленных/разбитых блоков в [crates/victory-shader/src/emit/bitcode.rs](../crates/victory-shader/src/emit/bitcode.rs) (`follow`, `take_term`, нормализация `terminate` и `phi`-предшественников).
* В [crates/victory-shader/src/emit/mod.rs](../crates/victory-shader/src/emit/mod.rs) расширен список compute-шейдеров для корректного Wave32-понижения (`CS_Tree_BatchCull_ValidateInst*`, `CS_TransmissionVolumetrics_VolumePortalsOnly`, `CS_TransmissionVolumetricsSubmerged`).
* В [crates/victory-shader/src/emit/wave64_tests.rs](../crates/victory-shader/src/emit/wave64_tests.rs) добавлены GPU-регрессионные тесты:
  * `divergent_jump_backedge_loop_before_wave64_exchange_on_gpu`;
  * `multi_wave_scalar_branch_uses_half_meets_and_runs_on_gpu`.

---

## 3. Сопутствующие исправления RT-пайплайна

В процессе отладки полного RT были устранены ещё три проблемы:

1. **Запуск `CS_ScreenProbes_ActivateRays` при `VICTORY_BVH_BUILDER=1`** ([crates/victory-gpu/src/pipeline.rs](../crates/victory-gpu/src/pipeline.rs)):
   * Ранее `CS_ScreenProbes_ActivateRays` отключался навсегда на этапе загрузки контейнера, если не задан `VICTORY_RAYS=1`, даже когда включён `VICTORY_BVH_BUILDER=1`.
   * Вынесена динамическая проверка `shader.activate_rays && !victory_shader::emit::rays() && !builder_runs()` и добавлена защита `b.pipelines.is_empty()` в `builder_runs()`, чтобы проход автоматически включался после готовности пайплайнов BVH-билдера. Добавлен тест `activate_rays_detected_by_container_name`.
2. **Когерентность алиасинга текстур `UAV -> SRV`** ([crates/victory-gpu/src/draw.rs](../crates/victory-gpu/src/draw.rs)):
   * Функция `readable()` теперь возвращает флаг `aliased: bool`, при UAV-записи помечает список через `list.changed_something()`, а кеширование `fresh_tables` и `listed.ready` отключается для алиасированных SRV-таблиц, чтобы последующее чтение алиасированного SRV всегда получало свежие тексели после UAV-прохода.
3. **Лимит догрузки страниц BVH/геометрии по page-fault** ([crates/victory-gpu/src/memory.rs](../crates/victory-gpu/src/memory.rs)):
   * Прежний жёсткий лимит `FAULTS_ALL = 2048` (128 MiB) исчерпывался за первые ~19 секунд потоковой загрузки катсцен, после чего новые страницы BVH и геометрии переставали подгружаться (`made=0`) и читались нулями.
   * Значения по умолчанию увеличены до `DEFAULT_FAULTS = 256` (за кадр) и `DEFAULT_FAULTS_ALL = 16_384` (1 GiB, ограничено `MOST`), с возможностью переопределения через `VICTORY_MEMORY_FAULTS` / `VICTORY_MEMORY_FAULTS_ALL` и тестом `fault_limits_parse_and_clamp`.

---

## 4. Верификация

* **Статический анализ:** `cargo clippy --workspace -- -D warnings` — 0 предупреждений, 0 ошибок.
* **Тесты на живой RTX 5090:**
  * `cargo test -p victory-gpu --lib` — **390 passed, 0 failed** (включая `indirect::tests::card_runs_wide_indirect_dispatches`);
  * `cargo test -p victory-shader --lib wave64_tests` — **17 passed, 0 failed** (включая GPU-тесты `Jump`-циклов и Wave64-обменов).
* **Сборка release:** `cargo build --release --bin victory` собрана чисто, PE-экспорты `D3D12SDKPath` и `D3D12SDKVersion` подтверждены.
* **Проверка в игре (полный RT, 0 пропущенных шейдеров):**
  * комната допроса Люсии (Люсия и соцработник) — горизонтальная полоса `16×16` и шлейф прошлого кадра полностью отсутствуют;
  * сцена на лодке (деревья, силуэты, поверхность воды, под водой) — чёрные квадраты `16×16` полностью отсутствуют.
* **Зачистка:** удалён временный модуль `probe_guard.rs`, все диагностические хуки, промежуточные батники `Test-*.bat` / `01-*.bat`, все дампы `dump_*.ppm` / `dump_*.bin`, логи `last-run*.log` / `run.log` и временные дизассемблированные шейдеры.
