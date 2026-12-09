# R3 — списки / сабмит: A5 list-reuse, A8 skip-untouched-lists

- **Дата:** 2026-12-09. Изучал координатор в основной сессии (субагент упал в квоту провайдера).
- **База:** наша `windows10` HEAD `20f98d4`, `larp-main/` read-only. Номера строк — текущий диск.

## 1. Резюме вердиктов

| Фича / срез | Вердикт | Брать? | Флаг |
|---|---|---|---|
| A5: пропуск `clear()` в `reset()` по dirty-флагу | **OURS-BETTER** | SKIP | — |
| A5: пул `SPARE_STATES` (переиспользование `draw::State` с сохранением capacity) | **COMPLEMENTARY** | **ДА** | `VICTORY_STATE_POOL=0` откат, дефолт ON |
| A5: батчинг локов `IDLE` в `recycle()` | **COMPLEMENTARY** | **ДА** | тот же флаг |
| A8: пропуск пустых title-списков в сабмите | **COMPLEMENTARY** | **ДА, opt-in OFF** | `VICTORY_SKIP_UNTOUCHED_LISTS=1` включить, дефолт OFF до рига |

## 2. A5 — list reuse

### Механизм larp
- `larp-main/crates/larp-gpu/src/list.rs:312-317`: `SPARE_STATES: Mutex<Vec<draw::State>>` (cap `IDLE_MOST.0=1024`), `spare_state()` = pop или new. Очищенные State переиспользуются — векторы/мапы не растут заново каждую запись.
- `:362-411` `recycle()` при `opt_list_reuse()`: собирает states в Vec, `state.clear()` каждый, drop uploads, `host.release()` + `scratch_kept()`, затем **один** лок `SPARE_STATES` на все states и **один** лок `IDLE` на все hosts (с байт-бюджетом `IDLE_MOST.1=256MiB`). Без флага — поэлементные локи (:413-424).
- `host.rs:11963-11973` `reset()`: `if !opt_list_reuse() || self.dirty { self.clear(); }` — пропуск clear у уже освобождённого списка; `dirty` ставится в `open_side(LEASE_LIST)` (:12011).
- `host.rs:12230-12233` `own_back()`: `if opt_list_reuse() && !self.has_away.swap(false) { return; }` — guard на пустой away-набор.

### Наша реализация
- `crates/victory-gpu/src/host.rs:10555-10649` `HostList::reset()`: **уже сильнее larp** — при `left_open` calls/epoch == title_calls+1/epoch+1 && !holding && !has_recorded_work() (:10559-10574) пропускает **весь D3D12 reset аллокатора/списка** (не только clear). У larp dirty-флаг пропускает лишь `clear()`, но `open()` всё равно делает D3D12 Reset. Наш `reset_gen` (:10655) + `epoch`/`buf_epoch` дают точную инвалидацию кэшей `draw::State`.
- `crates/victory-gpu/src/list.rs:303-447`: наш `IDLE`-пул host-списков **богаче** larp: `VICTORY_LIST_POOL` ON, `VICTORY_LIST_IDLE_MOST` (дефолт 512, clamp 16..4096), `IDLE_BYTES=256MiB`, **trim** по простою (`VICTORY_LIST_IDLE_TRIM_S`, `low`/`since_ms`, `TRIM_FLOOR=16`, `TRIM_PER_TICK=32`) — у larp trim нет.
- **НО** `recycle()` (:405-426): `drop(_state)` (:411) — **пула `draw::State` у нас НЕТ**. Каждый detach забирает State из `List.state`, recycle его дропает, следующая запись создаёт `State::default()`. Наш `draw::State` (draw.rs:668-797) **тяжелее** larp-овского: 6 HashMap (`root_views`, `root_tails`, `fresh_tables`, `fresh_by_content`, `root_srv_slots`, `root_uav_slots`), Vec'и (`graphics`, `compute`, `targets`, `target_handles`, `viewports`, `scissors`, `dynamic`, `shared`, `ambient_tables`), массивы `[VertexView;32]`, `[[u8;32];2]`, `[[u64;32];2]`, slab. `State::reset()` (draw.rs:1670-1673) = `*self = State::default()` — **вся capacity теряется**. На списках с тысячами draw это повторный рост мап/векторов каждую запись — прямой вклад в `rst+cls` и аллокации.
- `recycle()` берёт лок `IDLE` **дважды на элемент** (:413 проверка len, :421 push) — у larp с флагом один лок на батч.
- `Detached::_state.tables_done()` (list.rs:281) уже возвращает динамические слоты до recycle — предусловие безопасного пула выполнено.

### Вердикт и дизайн
- **dirty-срез: SKIP** — наш untouched-fast-path в reset() сильнее.
- **Пул State + батчинг IDLE: COMPLEMENTARY, брать.** Дизайн:
  1. Новый `static SPARE_STATES: Mutex<Vec<draw::State>>` в `list.rs` (cap = `idle_most()`, переиспользовать наш конфиг).
  2. В `draw::State` добавить `fn recycle_clear(&mut self)` — полный сброс всех полей **с сохранением capacity** мап/векторов (`.clear()` на HashMap/Vec, скаляры в default, `slab=None`, `tables_gone=false`, bound_psos/resolved_pipeline/host_* обнулить). НЕ `*self = default()`. Покрыть тестом «после recycle_clear все поля как у default, capacity сохранена».
  3. В `recycle()`: вместо `drop(_state)` — `_state.recycle_clear()` + сбор в Vec; после цикла один лок `SPARE_STATES` (push до cap) и один лок `IDLE` (батч-push с байт-бюджетом). Сохранить наш trim.
  4. В `detach`/`detach_parts` (list.rs:584,594,657): новый State брать из `spare_state()` вместо `Default::default()`.
  5. Флаг `VICTORY_STATE_POOL=0` → старое поведение (drop + per-element локи). Дефолт ON (безопасно: tables_done уже возвращает слоты; пул не держит GPU-ресурсы).
  6. **Инварианты:** не трогать `reset()` fast-path, `reset_gen`/`epoch`, `ListViews`/`view_gen`/`SharedTables`/`kept_raw`. Пул State не взаимодействует с дескрипторными локами (R1).
- **Риски:** низкие. Главный — неполный `recycle_clear` (забытое поле → stale binding). Митигация: тест сравнения с `State::default()` по всем полям + тест «повторная запись после пула даёт те же dynamic slots».
- **Объём:** ~120 строк (recycle_clear ~60, пул+батчинг ~40, тесты ~20+).
- **Файлы:** `list.rs`, `draw.rs` (только `State::recycle_clear` + тест; НЕ трогать `heap_buffers`/`tables_with_extents` — там R2 SKIP). Пересечений с R1/R4 нет.

## 3. A8 — skip untouched lists

### Механизм larp
- `host.rs:11126-11151`: в цикле сабмита `list.released()` → `allocators::skipped()` (существующее); иначе при `opt_skip_untouched_lists() && !pix::capturing() && !own && list.is_title() && !had_deferred && list.skippable_after_steps()` → список **не исполняется**, `cardzones::discard(list)`, `hudless::submitted(...)`, остаётся в `runs` для reset аллокатора. Внутренние списки слоя (present/rt/capture/passrec) никогда не пропускаются — пишут прямо в host-list минуя deferred.
- `host.rs:12606-12610` `skippable_after_steps()` = `!has_barrier && !queries.has_work() && named.is_empty()` — дополнительные guard'ы поверх `untouched()`.
- Тест `host.rs:19528` `skippable_after_steps_guards_barriers_queries_and_preserves_untouched`.

### Наша реализация
- `host.rs:11418-11437` `untouched()` **уже есть**: проверяет deferred (copies/uploads/pooled/prelude/shared/kept/textures/writes/backs/texture_backs) + `states`/`twins` пусты. **Но используется только в `cut()`** (list.rs:477 — wait не режет пустой список), **не в сабмите**.
- `host.rs:9495-9524` цикл сабмита: `run_deferred` → `plan_prelude` → **безусловный** `lists.push(list.list.cast().ok())` (:9522). Пропуска пустых списков нет. `has_recorded_work()` (:10733) = prelude_uploads || deferred.copies || states — уже используется в reset fast-path.
- **Классификации title/internal у нас нет** (0 хитов `is_title`/`mark_title`). `runs` в `fn submit` (:9240) приходят из `detach_parts` (title-сторона), но preludes/sync/own_record (CardSteps) вставляются в тот же вектор `lists` (:9503-9523); present/capture/replay/bake имеют отдельные пути ExecuteCommandLists (:8566,:8700,:8892,:9009). Bake-список проверяет `has_recorded_work()` (draw.rs:3515).
- `untouched()` **не покрывает**: прямые native `ResourceBarrier` (наши NARROW-барьеры могут писаться прямо в список), occlusion queries, indirect execution, markers/notes, bottom-of-pipe writes вне deferred. Для пропуска нужен расширенный guard.

### Вердикт и дизайн
**COMPLEMENTARY, брать как opt-in OFF** (средний риск, нет GPU для A/B; аудит сам требует A/B перед включением).
1. Новый `HostList::skippable_for_submit()` = `untouched()` && !has_barrier (новый AtomicBool, ставится при любой прямой записи барьера) && queries пусты && indirect_run None && notes пусты && !holding. **Locate-шаг при реализации:** найти все прямые `self.list.ResourceBarrier`/`BeginQuery`/`ExecuteIndirect`/`SetMarker` в host.rs и поставить guard-флаги.
2. В цикле сабмита (:9495): если `VICTORY_SKIP_UNTOUCHED_LISTS=1` && !capturing && список title-derived (не prelude/sync/own — они идут отдельными слотами) && !had_deferred (run_deferred вернул пусто) && skippable_for_submit() → **не push'ить** `list.list.cast()`, но сохранить индексную структуру `firsts`/`groups_of`/`ends` (наш аналог «остаётся в runs»): либо push None-слот с пометкой, либо аккуратный сдвиг. Счётчик `SKIPPED_UNTOUCHED` под diagnostics + строка в frame-line.
3. **Никогда не пропускать:** prelude/sync/own_record слоты, списки с planned_prelude (prelude несёт texture transitions), capture/replay/bake/present (отдельные пути, но проверить что не попадают в runs).
4. Дефолт **OFF**; включение только после рига с A/B по `victory-submit` и визуальной проверки (не пропущен ли реальный work).
- **Риски:** средние. Пропуск списка с реальным work = визуальная регрессия/зависание. Митигация: расширенный guard + тесты (барьер/query/indirect/marker делают список не-skippable) + OFF-дефолт + счётчик.
- **Объём:** ~100 строк + locate прямых записей (~30 мин чтения).
- **Файлы:** `host.rs` (регион сабмита :9495-9524 + новый guard-метод + флаги прямых записей). **Делит host.rs с R4** (release/copies) → сериализовать: R3 правит submit-цикл, R4 — release_held/send регионы. Пересечений с R1/R2 нет.

## 4. Итог трека
- Брать: **пул State + батчинг IDLE** (низкий риск, дефолт ON, откат `VICTORY_STATE_POOL=0`) и **skip-untouched** (opt-in OFF, `VICTORY_SKIP_UNTOUCHED_LISTS=1`).
- SKIP: dirty-срез reset (наш сильнее).
- Кэш шейдеров не трогается. Инварианты ListViews/NARROW/sync_bake не затрагиваются.
