# R4 — Release-held / COM-reaper (A4) и Copy-batch (A9): сравнение с нашей реализацией

- **Дата:** 2026-12-09
- **База:** `C:\work\git\my-repos\fox`, ветка `windows10`, `HEAD = 20f98d4`.
- **Форк:** `larp-main/` (read-only, gitignored). Номера строк сверены с диском.
- **Статус:** только анализ. Исходники не изменялись, `git commit/checkout/fmt`, `cargo build/test` не выполнялись.
- **Правило вердикта:** приоритет larp только если его реализация объективно лучше нашей **для нашей архитектуры**; иначе оставляем нашу.

---

## 1. Резюме вердиктов

| Фича | Механизм larp | Наш эквивалент | Вердикт | Что берём |
|---|---|---|---|---|
| **A4** `LARP_OPT_RELEASE_HELD` + COM-reaper | (a) `release_held` try_lock + RECHECK; (b) bounded reaper 64 MiB, below-normal | `queue::release_held` + `behind`-лейн; `victory-bury` (unbounded, count-cap 1M, normal priority) | **COMPLEMENTARY** | Только гигиена reaper: байт-бюджет 64 MiB + bounded `try_send` + below-normal priority. Опционально try_lock+RECHECK для non-behind fallback. **НЕ** брать `reap_now`/немедленный drop и **НЕ** убирать `bury_lag`. |
| **A9** `LARP_OPT_COPY_BATCH` | слияние `pieces_send`+`small_send`+`heapfeed` в один `copy_send_refs` на COPY-очереди, `CopyRef` (0 COM-клонов), коалесинг, enhanced barrier | Единый DIRECT-prelude (`SendPreludeBundle`) в одном `ExecuteCommandLists`, 0 per-copy COM-клонов, коалесинг `joined`/`normalized_ranges`, `CARD_COMPARE_BATCH` | **OURS-BETTER / SKIP** | Ничего. У нас нет трёх раздельных copy-сабмитов для слияния; проблема A9 уже решена архитектурно. Слияние невозможно без нарушения инвариантов (upq запрещён, sync_bake/Copy Engine, partial-mip). |

**Ключевой вывод:** обе фичи larp целятся в узкие места, которых у нас **в том же виде нет**. Наши `copies = 11.6 ms` — это CPU-refresh host-копий (title memory → shadow), а `copying back = 6.6 ms` — merge результатов GPU в title memory (`land.rs`). A9 (число GPU copy-сабмитов) не адресует ни то, ни другое. A4-конкуренция за `RELEASING` на сабмит-пути у нас снята `behind`-лейном (дефолт лаунчера). Реальный остаточный выигрыш — только гигиена фонового COM-drop (байт-бюджет, non-blocking, приоритет).

---

## 2. Фича A4 — `LARP_OPT_RELEASE_HELD` + COM-reaper

### 2.1. Механизм larp (точные символы)

Флаг: `perf_flags.rs:51-58` `opt_release_held()`, дефолт **ON**, `LARP_OPT_RELEASE_HELD=0|off` выключает (`flag_on` :19-24 тримит пробелы — `set ...=0 ` в `.cmd` работает).

**Срез (a) — non-blocking `release_held`** (`queue.rs`):
- `RELEASING: Mutex<()>` — file-static (:136); `RECHECK: AtomicBool` (:139).
- `release_held(all, by: Releaser)` (:537-569): спекулятивные проходы (`by ∈ {Queue, Helper, Watcher}`, `!all`) делают `RELEASING.try_lock()` (:548); при `WouldBlock` ставят `RECHECK=true` (:547) и **возвращаются без блокировки**. Текущий держатель после своего прохода перечитывает `RECHECK` (:556-568) и при необходимости повторно берёт лок через `try_lock`.
- `Fence` и `Present` **остаются синхронными** (`releasing(by)` :554, блокирующий `lock`), чтобы быстрый rewind fence не спрятал промежуточное значение сигнала; present дренит синхронно.
- `release_held_at_present(late)` (:574-589): normal+forced проходы под **одним** guard, затем recheck `RECHECK`.
- `Releaser` enum (:143-158), `RELEASE_WAITED[5]` — µs ожидания лока по каждому вызывающему (:162-176), `releasing(by)` (:165-170) считает ожидание.

**Срез (b) — bounded COM-reaper** (`host.rs:1620-1788`):
- `ReleaseEntry = (u64 token, usize bytes, Box<dyn Any + Send>)` (:1623); `RETIRED_RELEASE: Mutex<Vec<ReleaseEntry>>` (:1624) — **отдельно** от `RETIRED` (:1604), который может держать completion-действия (`rt::Remake`).
- `REAPER_BYTES: AtomicUsize` (:1627), `REAPER_BYTE_BUDGET = 64*1024*1024` (:1628).
- `retire_release(bytes, object)` (:1630-1668): idle-gate → inline drop; гонка регистрации (`SUBMIT_WINDOW`, `REGISTERING & REG_TOKEN_MASK`) → `pending_release`; `started <= FINISHED` → inline drop; иначе push в `RETIRED_RELEASE`.
- `reaper_tx()` (:1670-1696): `OnceLock`, **`sync_channel(64)`** (bounded), поток **`larp-reaper`** (:1676), `SetThreadPriority(THREAD_PRIORITY_BELOW_NORMAL)` (:1681-1683). Цикл: `drop(batch); REAPER_BYTES.fetch_sub(bytes)` (:1685-1690).
- `bury(finished)` (:1703-1761): `RETIRED` **всегда дропается синхронно** до возврата (:1719, там completion-эффекты); `RETIRED_RELEASE` партиционируется по `finished`; `batch_bytes` суммируется (:1737-1739). Offload при `opt_release_held() && batch_bytes <= BUDGET && tx` (:1740-1742):
  - `REAPER_BYTES.fetch_add(batch_bytes)` (:1744);
  - если `prev + batch_bytes <= BUDGET` → `tx.try_send((batch_bytes, release_done))`; при `Full | Disconnected` → **`fetch_sub` откат + inline drop** (:1746-1755);
  - если сверх бюджета → **`fetch_sub` откат** (:1758) + inline drop (:1760).
  - Учёт байт корректен на **каждом** fallback-пути.
- `reap_now(bytes, object)` (:1765-1788): **немедленный** offload уже settled-объекта (token 0), та же бюджет/откат-логика; иначе inline.
- Потребители: `descriptor/stage.rs:275,477` `retire_release(0, resource)`, `:521` `reap_now(0, ready)`; `pieces.rs:749,872` `reap_now`; `shadow.rs:1638` `retire_release(shadow.len, shadow)`; `host.rs:8166,8216` батчевый `retire_release` после copy-send.

**Что такое settled:** объект, чей токен сабмита `<= FINISHED` (все сабмиты, которые могли его использовать, завершены). `reap_now` вызывается для таких объектов вне `bury` (например, `pieces.rs` после подтверждения завершения).

### 2.2. Наша реализация (точные символы)

**`release_held` / `RELEASING`:**
- `queue.rs:321-442` `release_held(all: bool)`. **Первым делом** `if behind::on() { behind::wake(); return; }` (:322-326). Только если behind выключен — file-local `static RELEASING: Mutex<()>` (:328) и **блокирующий** `lock(&RELEASING)` (:333) для **всех** вызывающих. Нет try_lock, нет RECHECK, нет `Releaser`, нет счётчиков ожидания.
- `behind::on()` (`queue/behind.rs:796-804`) = `(VICTORY_ASYNC_SUBMIT=1 || thin::wanted()) && started()`. `thin::wanted()` (`list/thin.rs:77-80`) требует `VICTORY_THIN=1`.
- **Лаунчер ставит `VICTORY_ASYNC_SUBMIT=1`** (`apps/victory-launcher/src/config.rs:1030`), `VICTORY_THIN=1` (:1388), `VICTORY_SPLIT_SEND=1` (:1166), `VICTORY_BURY_ASIDE=1` (:1054). → **behind ON по умолчанию на нашем риге.**
- `queue::execute` (:577-657): при `behind::on()` → `behind::submit(this, lists); return` (:591-594). Title-поток **не касается `RELEASING`**. Воркер `victory-submit` (`behind.rs:828-842`) обрабатывает `Job::Run/Joined/…` напрямую (`execute_late`/`execute_parts`, :682-708), **не вызывает `release_held`/`RELEASING`**.
- Вызовы `release_held(false)` при behind ON — это просто `behind::wake()`: `fence.rs:161,207`, `queue.rs:206,297,649,800,971,976,982`, `host.rs:6042,6063`.

**Фоновый COM-drop (`victory-bury`):**
- `host.rs:813-871` `bury(finished)`. Выделенный поток **`victory-bury`** (:834), `VICTORY_BURY_ASIDE` дефолт ON (`=0` возвращает inline, :829).
- Канал **`std::sync::mpsc::channel`** — **unbounded** (:832). Отправка `sender.lock().send(done)` (:851) — блокирующий lock на sender, но сама отправка в unbounded канал не ждёт ёмкости.
- Cap **по числу записей**: `BURY_MOST = 1_000_000` (:808), `BURY_WAITING: AtomicU64` (:805). При превышении или ошибке отправки → **inline drop на вызывающем** (:856-869) + лог. **Байт-бюджета нет.**
- **Приоритет потока не задан** (normal). Дропает **все** `Retired` (`Any(Box<dyn Any>)` + `Resource(ID3D12Resource)`, :159-163) — **нет разделения release-only / completion**.
- `bury_lag()` (:796-802): дефолт **64 сабмита** (16 на `limited_host_ram`), `VICTORY_BURY_LAG=0` отключает. Объекты держатся ~2 лишних кадра — защита от page-fault device-loss (комментарий :790-795, инцидент 2026-11-25).
- `retire()` (:672-686): inline drop **только** при `bury_lag()==0 && started<=FINISHED`; с дефолтным lag 64 — **никогда inline**, всегда в `RETIRED`. `retire_resource` (:689-699), `retire_resources` (:702-719) — аналогично.
- `bury` вызывается из `settle` (`host.rs:8431, 9177, 9916`) — landing/settle-поток drenит `RETIRED` под локом (O(n) collect, **без COM Release**) и шлёт в `victory-bury`. `uav_pool::drain_retired_uavs(finished)` (:814) — inline.

**Амортизация `RETIRED`-лока (Пакет AN):**
- `retire_resource_batched` (:746-760) / `retire_resources_batched` (:764-778): thread-local `THREAD_RETIRED` (:736-739), flush при `THREAD_RETIRED_FLUSH = 256` (:741). Амортизирует глобальный `RETIRED` mutex на `victory-thin` воркерах. `flush_thread_retired` (:781-788); `ThreadRetired::Drop` (:728-734) flush при выходе потока.
- `forget_resource` (`descriptor.rs:1768-1818`): амортизированный epoch-bump **1/256** (`FORGOTTEN_BUF`/`FORGOTTEN_TEX`, :1806-1814). **Это другой срез** — инвалидация кэшей дескрипторов, **не** COM-drop. Не пересекается с reaper.
- `let_go_idle` (`resource.rs:3027+`, `shadow`/`texture`): раз в секунду (`sweep`, `host.rs:615-662`) retire idle host-копий → `RETIRED` → `victory-bury`.
- Финальный `Release` тайтла: `object.rs:184-203` `release_boxed` → `free_boxed` (:207-220) дропает `Box<Resource>` inline; `Resource::drop` (`resource.rs:4726-4732`) тяжёлую host-копию гонит через `host::retire` (**off-thread**). Т.е. тяжёлый COM уже не на title-потоке.

### 2.3. Сравнение

| Аспект | larp | ours | Кто лучше для нас |
|---|---|---|---|
| Конкуренция за `RELEASING` на сабмит-пути | try_lock + RECHECK для спекулятивных проходов | **behind-лейн убирает `RELEASING` с title/submit-пути вообще** (дефолт ON) | **OURS** — проблема уже архитектурно снята; try_lock полезен только non-behind fallback |
| Фоновый COM-drop | `larp-reaper`, bounded `sync_channel(64)` | `victory-bury`, unbounded channel | Эквивалент по факту offload; larp лучше по гарантиям (см. ниже) |
| Ограничение удержанной RAM | **байт-бюджет 64 MiB** | cap 1M **записей** (не байт) | **LARP** — 1M мелких refs vs несколько огромных буферов: наш cap не ограничивает RAM |
| Non-blocking guarantee | `try_send` + inline fallback с откатом байт | блокирующий `sender.lock().send` (unbounded) | **LARP** — landing-поток никогда не ждёт reaper |
| Приоритет reaper | **BELOW_NORMAL** | normal | **LARP** — на 8C/16T 7800X3D не крадёт циклы у `victory-submit`/воркеров |
| release-only / completion split | да (`rt::Remake` синхронно) | нет (дропаем всё off-thread) | **OURS/SKIP** — у нас нет host-RT; `bury_lag` уже гарантирует безопасность off-thread drop |
| Немедленный drop settled (`reap_now`) | да | **нет — `bury_lag=64` намеренно** | **OURS** — немедленный drop нарушит нашу защиту от page-fault device-loss |
| Амортизация глобального лока | `SUBMIT_WINDOW`/`pending_release` | `THREAD_RETIRED` flush 256 + `STARTED+queued` | Эквивалент (разные решения одной гонки регистрации) |

**`retire_resource_batched`/`forget_resource` vs larp reaper — это разные срезы:**
- `retire_resource_batched` — амортизация **лока** `RETIRED` (thread-local буфер), не место дропа.
- `forget_resource` — амортизация **epoch-инвалидации дескрипторных кэшей**, вообще не COM-drop.
- larp reaper — **место и бюджет дропа** COM. Наш аналог reaper — `victory-bury`, а не эти две функции.

### 2.4. Вердикт A4: **COMPLEMENTARY**

Ядро (фоновый drop + снятие конкуренции с сабмит-пути) у нас **уже есть** и для нашей архитектуры лучше (behind-лейн + `bury_lag`). larp объективно лучше только в **гигиене фонового дропа**: байт-бюджет, bounded non-blocking канал, below-normal приоритет. Берём **только эти три среза**. `reap_now`/немедленный drop и removal `bury_lag` — **не брать** (ломают наш инвариант). try_lock+RECHECK — опционально, ценность низкая (только non-behind fallback).

---

## 3. Фича A9 — `LARP_OPT_COPY_BATCH`

### 3.1. Механизм larp (точные символы)

Флаг: `perf_flags.rs:33-36` `opt_copy_batch()`, дефолт ON.

- `CopyRef<'a>` (`host.rs:582-589`): заимствованный `{class, to: &ID3D12Resource, from: &ID3D12Resource, offset, at, len}` — **ноль per-copy COM-клонов** (vs owned `CopyUp` :569-576).
- `small_and_heap_send(number)` (:8084-8219): drenит `pieces::take()` + `shadow::owned_sends(number)` (partition на readback/up) + `heapfeed::take_for_send(number)`. Строит **один** `Vec<CopyRef>` (pieces + up non-readback + heap) → `copy_send_refs(number, &copies)` (:8139). Батчевый retirement: `retire_release(retired_bytes, (pieces, retired_up, retired_shadows))` (:8166).
- **Readback остаётся на GRAPHICS** (:8077-8080 комментарий, :8172-8218): `graphics_send(SEND_READBACK)` + `small_list` `CopyBufferRegion`, позади compute-полётов.
- `copy_send_refs` (:8357-8459): `copy_stream::prepare` → runs. При `opt && count>1 && list.cast::<ID3D12GraphicsCommandList7>()` OK: **один** list7, все runs с **`COPY_DEST→COPY_DEST` global enhanced barrier** между ними (:8388-8410), один `Close` + один `ExecuteCommandLists` на `copy_queue` (:8411-8412). Fallback (нет list7): per-run отдельные списки/сабмиты (:8432-8458). `signal_copies` (:8465-8475) — один fence-сигнал; `behind_copies(queue)` (:8486-8506) — host-очереди ждут copy-fence.
- `copy_stream.rs`: `prepare`/`linear` (:13-38) — fast path `Runs::Direct` когда вход уже упорядочен+disjoint; `emit` (:61-74) сортирует run по `(dst,src,at)` при `batch && len>2`; `send` (:78-109) коалесит смежные spans **только** в одинаковых `(dst,src,class)` и contiguous по обоим offset. `copy_runs`/`copy_runs_core` (`host.rs:631-671+`) выбрасывает копии, полностью перезаписанные более поздними, и режет перекрывающиеся на упорядоченные runs.
- Submit-цикл (:11196-11254): при ON `pieces_send` пропускается (:11198), `small_and_heap_send` заменяет `small_send`+`heapfeed::send` (:11242-11243). **`texture_send` (texevents/mips) остаётся отдельным** (:11205) — unified path покрывает **только буферные** копии, не texture-uploads.

**Как определяется disjoint/overlap:** `Spans` (BTreeMap, :592-621) `covers`/`meets`/`add`; `copy_runs_core` строит runs так, что внутри run никто не пишет байт другого, а пересекающиеся байты пишутся более поздним run последним (очередь исполняет по порядку). `ordered_copies` (:648-669) — bounded fast-check ascending disjoint spans (≤8 буферов).

### 3.2. Наша реализация (точные символы)

**Что такое наши `copies`/`copying back`:**
- Frame-line `host.rs:14877-14879`: `copies {copy_ms} ms` = **CPU-refresh** host-копий (title memory → shadow), параллелится `VICTORY_WIDE_REFRESH` (:12727-12743, дефолт ON на ≥4 CPU). `copying back {back_ms} ms` = `relay_land`/`land.rs` merge результатов GPU в title memory. **Ни то, ни другое не есть число GPU copy-сабмитов**, которое оптимизирует A9.
- `land.rs:1-30`: pieces режутся в job'ы для нескольких потоков (`VICTORY_LAND`, дефолт ON), merge в один проход (`safecopy::merge`). `texback.rs` — readback текстур, которые читает CPU тайтла.

**Наш GPU buffer-upload путь (эквивалент copy-send):**
- `card_take` (`host.rs:7206/7229`) → `shadow::card_dirty(sent_as)` (:7245; диапазоны коалесены `shadow.rs:joined` :1353 / `coalesce_ranges` :1656) → `card_record` (:7290+) пишет **все** dirty shadow-ranges как `CopyBufferRegion` в **один** `sync`-prelude список (:7359-7366), батчевые барьеры (:7385-7387), затем `CARD_COMPARE_BATCH` compute-проходы (:7388+, const :3531, `VICTORY_CARD_BATCH` :3628).
- `normalized_ranges` (:4862, используется :7496) — сортировка/коалесинг compare-spans, zero-alloc borrow когда уже sorted+disjoint.
- `sync_card_tables` (`descriptor/host.rs:514-577`): `CopyBufferRegion` + батчевые `SRV↔COPY_DEST` барьеры в **тот же** prelude-список.
- `record_send_preludes` (`host.rs:16129-16213`): `SendPreludeBundle {fence, allocator, lists, plans}` (:128-133), пул, retirement за GPU-fence (`return_send_preludes` :16215). Prelude-списки **препендятся в единственный `ExecuteCommandLists`** сабмита (`CardBefore` комментарий :4184-4197; submit :9852-9856). Дополнительные `ExecuteCommandLists`-группы — **только** diagnostics-timing (`VICTORY_GPU_TIMING`, :9819-9828) или value-wait cuts.
- **Ноль per-copy COM-клонов:** копии пишутся заимствованными `&shadow.buffer`/`&staging`; `Arc<Shadow>` клонируется раз на shadow (не на копию) в `CardPlan._synced` (:4163).
- Выделенная COPY-очередь для буферов: `host/upq.rs` (`VICTORY_UPLOAD_QUEUE`, opt-in size-gate :13-25). **Дефолт OFF; `>0` на Win10 ЗАПРЕЩЁН** (WDDM-фризы, инвариант). При OFF uploads на DIRECT.
- Texture first-uploads: `texture/ahead.rs` (`VICTORY_UPLOAD_AHEAD` opt-in :210-217), async COPY-очередь, байт-бюджет `MOST=64 MiB`/32 MiB (:42, `is_full` :261), admission control (:52-58), воркеры (:201-207).
- **Нет `heapfeed`-эквивалента** (larp-unique). **Нет `pieces`/`sparse` на дефолт-пути** (`tilepool`/`gpudetile` opt-in `VICTORY_WINDOWS_TILED`, мёртв на Win10 без CVV — см. A1).

**Наши инварианты, которые A9-слияние задело бы:**
- **sync_bake / Copy Engine:** `draw.rs:3511-3514` — `texture::ahead::drain()` (~0.8 ms Copy Engine) **до** исполнения bake-списка, чтобы placed bake-текстуры были 100% resident в VRAM без сталла за 35-42 ms graphics-кадром. `sync_bake` слоты идут через `ahead::take` (:4200-4206).
- **partial-mip guard:** `resource.rs:copy.grown` (:1379,1671,1856); `ahead::grown_on()` (`texture/ahead.rs:270-273`) дефолт **OFF**, чтобы mip-upgrade шёл через prelude и уважал `VICTORY_SHOW_NEW_LATER` без zeroed partial-mip overwrite.
- **UPLOAD_QUEUE запрет:** `upq.rs` дефолт OFF, `>0` на Win10 запрещён.

### 3.3. Сравнение

| Аспект | larp A9 | ours | Кто лучше для нас |
|---|---|---|---|
| Число copy-сабмитов | слияние 3 очередей в 1 | **уже 1** DIRECT-prelude в одном `ExecuteCommandLists` | **OURS** — сливать нечего |
| Per-copy COM-клоны | `CopyRef` borrowed = 0 | заимствованные refs = 0 | **EQUIVALENT** |
| Коалесинг смежных копий | `copy_stream::send` (same dst/src/class) | `shadow::joined`/`coalesce_ranges` + `normalized_ranges` | **EQUIVALENT** (cross-buffer коалесинг невозможен у обоих) |
| Упорядочивание overlap | enhanced `COPY_DEST` barrier на одном list7 + cross-queue fence | естественный порядок записи + барьеры в одном DIRECT-списке, **без cross-queue wait** | **OURS** — нет COPY/DIRECT contention и WDDM-фризов на Win10 |
| Батчевый retirement | `retire_release` одним батчем | `SendPreludeBundle` за fence + `retire`/`victory-bury` | **EQUIVALENT** |
| Что оптимизирует | GPU submit-count / COM / барьеры | наши `copies`=CPU-refresh, `copying back`=merge | **A9 не адресует наши узкие места** |

### 3.4. Вердикт A9: **OURS-BETTER / SKIP**

Честная оценка риска: **слить наши пути нельзя, не задев инварианты.** У нас нет трёх раздельных copy-сабмитов (`pieces_send`/`small_send`/`heapfeed`) — буферные uploads, card-tables и card-steps уже записаны в единый `SendPreludeBundle`, препенднутый в один `ExecuteCommandLists` на DIRECT, с нулём per-copy COM-клонов, коалесингом и батчевым `CARD_COMPARE_BATCH`. Проблема, которую решает A9, у нас **уже решена архитектурно** (иначе: единый DIRECT-prelude вместо отдельной COPY-очереди + fence-упорядочивание).

Попытка «взять A9» означала бы либо ввести отдельную COPY-очередь (`upq` — **запрещён** на Win10), либо реструктурировать единый prelude ради нуля выигрыша, либо слить texture-upload (`texture::ahead`) с буферным — что **сломает sync_bake `ahead::drain()`** и partial-mip guard. Наши `copies 11.6 ms` / `copying back 6.6 ms` — CPU-стороны, A9 их не трогает.

**Берём: ничего.** Единственная теоретически переносимая идея — «выбрасывать копии, полностью перезаписанные более поздними» (`copy_runs`) — у нас уже покрыта: write-watch journal дедуплицирует refresh раз на сабмит на shadow (`Step::Refresh` :4212-4215), а перекрывающиеся upload-диапазоны union'ятся коалесингом. Материального COMPLEMENTARY-среза нет.

---

## 4. Дизайн интеграции одобренного (A4-гигиена reaper)

### 4.1. Флаг / дефолт

- **`VICTORY_OPT_RELEASE_HELD`** (новый), дефолт **ON**, `=0|off` → откат к текущему `victory-bury` (unbounded, count-cap, normal priority). Обоснование дефолта ON: байт-бюджет + bounded non-blocking + below-normal — строгие улучшения с inline-fallback, сохраняющим текущее поведение при перегрузке; риск низкий, откат тривиален. Совпадает с larp (дефолт ON).
- `VICTORY_BURY_ASIDE=0` **сохраняется** как полный откат к inline-drop (не ломать существующий флаг).
- GUI-переключатель (вкладка Performance/Diagnostics), применяется со следующего старта (поток создаётся один раз).
- Опциональный срез try_lock+RECHECK для non-behind `release_held` — под тем же флагом, **только** ветка `!behind::on()`.

### 4.2. Файлы / функции / порядок

**Шаг 1 — байт-бюджет + bounded канал + приоритет (`host.rs:bury`, :813-871):**
1. Добавить `static REAPER_BYTES: AtomicUsize` + `const REAPER_BYTE_BUDGET: usize = 64<<20` (рядом с `BURY_WAITING` :805). Для `Retired::Resource` байты ≈ `GetDesc().Width` (буферы) / layout size (текстуры); для `Retired::Any` — консервативная оценка 0 (не знаем размер) либо передавать `bytes` явно из вызывающих `retire*` (предпочтительно: расширить `retire_resource*` сигнатуру опциональным `bytes`, по умолчанию 0 — чтобы не ломать существующие вызовы).
2. Заменить `mpsc::channel` на **`sync_channel(64)`**; отправку — на **`try_send`**. При `Full | Disconnected` → **inline drop на вызывающем** + `REAPER_BYTES.fetch_sub` откат (зеркало larp :1746-1755). Сохранить существующий count-cap `BURY_MOST` как дополнительный предохранитель (или заменить на байт-бюджет — решить при реализации; байт-бюджет первичен).
3. Учёт: `fetch_add(batch_bytes)` перед `try_send`; если `prev + batch_bytes > BUDGET` → `fetch_sub` откат + inline drop (larp :1758-1760). Воркер после `drop(batch)` → `fetch_sub(bytes)` (larp :1687-1689).
4. В воркере `victory-bury` (:835-841) добавить `SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL)` (зеркало larp :1681-1683), под `#[cfg(windows)]`.
5. **НЕ трогать** `bury_lag` (:796-802) и порядок `retire` (inline только при lag==0). Немедленный drop settled (`reap_now`) **не вводить**.

**Шаг 2 (опционально) — try_lock + RECHECK для non-behind fallback (`queue.rs:321-333`):**
- Только в ветке `!behind::on()`:file-static `RELEASING` вынести из функции в модуль (или оставить local, но добавить `RECHECK: AtomicBool`). Спекулятивные вызовы (`all==false`, не present/fence) → `try_lock`; при `WouldBlock` → `RECHECK=true; return`. Держатель после прохода перечитывает `RECHECK`. Present/fence — блокирующие. **Дефолт-риг (behind ON) эту ветку не исполняет** — ценность только для `VICTORY_ASYNC_SUBMIT=0 && VICTORY_THIN=0`. Можно отложить.

**Стыковка с `queue/behind.rs`:** не требуется — behind-лейн не использует `RETIRED`/`bury` напрямую; `bury` вызывается из `settle`/landing, который behind-воркер тоже вызывает через `execute_late` → `host.settle`. Изменение `bury` прозрачно для behind. **Проверить:** `behind::queued()` (:474-476) участвует в `retire` stamp (`STARTED + queued`) — байт-бюджет не должен менять stamp-логику.

### 4.3. Защита инвариантов

- `bury_lag=64` (16 limited RAM) — **не менять**; немедленный drop не вводить.
- `CARD_COMPARE_BATCH` + Copy Engine `sync_bake` (`ahead::drain()`) — **не трогать** (A4 их не касается).
- `VICTORY_UPLOAD_QUEUE>0` на Win10 — **не трогать** (запрет остаётся).
- partial-mip guard (`copy.grown`, `grown_on` OFF) — **не трогать**.
- `VICTORY_SEND_CHANGED=1` отклонён — не возрождать.
- inline-fallback при перегрузке reaper сохраняет текущее поведение (drop на вызывающем) — RAM не раздувается сверх 64 MiB + count-cap.

---

## 5. Риски + обязательные юнит-тесты (без GPU)

### Риски A4-гигиены
- **Средний-низкий:** переход unbounded→bounded увеличивает inline-drop на landing-потоке под нагрузкой. Митигация: байт-бюджет 64 MiB + below-normal (reaper отстаёт реже) + count-cap предохранитель + env-откат.
- **Оценка байт для `Retired::Any`:** неточная (0) → бюджет может недооценивать удержание. Митигация: передавать `bytes` явно из `retire_resource*` (буферы/текстуры — основной объём), `Any` консервативно 0 + count-cap как backstop.
- **Гонка учёта:** `fetch_add`/`fetch_sub` должны быть парны на всех fallback-путях (иначе утечка/недоучёт бюджета). Покрывается тестами.
- **Приоритет below-normal:** на машинах с малым числом ядер reaper может отставать → чаще inline fallback. Приемлемо (защита RAM важнее латентности дропа).

### Обязательные юнит-тесты (без GPU, `#[cfg(test)]`)
1. **Байт-учёт при fallback:** `fetch_add` → over-budget → `fetch_sub` откат; `try_send Full` → откат + inline; `Disconnected` → откат + inline. `REAPER_BYTES` возвращается к 0 после drain. (Зеркало larp `host.rs:16292+` тестов `retire_release`, но на нашем `bury`.)
2. **Bounded канал:** при заполнении 64 слотов `try_send` даёт `Full` → inline drop, вызывающий не блокируется.
3. **Парность учёта:** property-тест (случайные батчи, случайные Full/over-budget) — инвариант `REAPER_BYTES == сумма байт в канале + в воркере` после каждого шага.
4. **Флаг-парсинг:** `VICTORY_OPT_RELEASE_HELD` unset/1/on/"" → ON; `0`/`off`/`OFF`/`0 `/` 0`/`\t0\r\n` → OFF (зеркало `perf_flags.rs:75-91`).
5. **`bury_lag` регрессия:** при `lag>0` `retire` никогда не дропает inline (stamp `STARTED+queued`), объекты уходят в `RETIRED`. При `lag==0 && started<=FINISHED` — inline.
6. **count-cap backstop:** `BURY_WAITING >= BURY_MOST` → inline drop + лог (существующее поведение сохранено).
7. **(Опц.) try_lock+RECHECK:** спекулятивный проход при занятом `RELEASING` возвращается без блокировки, ставит `RECHECK`; держатель после прохода видит `RECHECK` и повторяет. Тест на `std::sync::Mutex` + `AtomicBool`, без GPU.

### A9 — тесты не требуются (SKIP, изменений нет).
Существующий `normalized_ranges_matches_reference_across_shapes` (`host.rs:17735`) и `CARD_COMPARE_BATCH` WARP-тест (`indirect.rs:1230-1316`) остаются как есть.

---

## 6. Объём + пересечения с R3 (сериализация)

### Объём (строк)
- **A4-гигиена reaper:** `host.rs` ~60-90 строк (байт-статика, bounded канал, `try_send`+откат, приоритет, опциональный `bytes`-параметр в `retire_resource*`); флаг ~5-10 строк; юнит-тесты ~60-100 строк. **Итого ~130-200 строк.**
- **A4 опц. try_lock+RECHECK:** `queue.rs` ~40-60 строк + `Releaser`/счётчики ~30 (если брать). Можно отложить — дефолт-риг не исполняет.
- **A9:** **0 строк** (SKIP).

### Пересечения (сериализовать с R3)
R3 = submit-цикл (соседний отчёт; вероятно A8 skip-untouched + submit-loop). Общие регионы:

| Файл | Регион R4 (A4) | Регион R3 (submit) | Конфликт | Порядок |
|---|---|---|---|---|
| `host.rs` | `bury` :813-871; `retire*` :672-788; `bury_lag` :796-802 | submit :9780-9916; `settle` :9044-9206 (зовёт `bury` :8431,9177,9916); `card_take/card_record` :7206-7500 | **Косвенный:** R3 меняет submit/settle, которые зовут `bury`. Сигнатура `bury(finished)` не меняется → низкий риск. Если R3 трогает `retire` stamp — сверить с байт-учётом. | **R3 первым**, затем R4-гигиена `bury`. |
| `host.rs` | `record_send_preludes` :16129-16218; `CardBefore` :4184-4197 | submit prelude prepend :9852-9856 | A9 SKIP → R4 не трогает. R3 может трогать prelude/submit. | R3; R4 не конфликтует (A9 SKIP). |
| `queue.rs` | `release_held` :321-442 (опц. try_lock ветка :328-333); `execute` :577-657 | `execute`/`release_held`/behind-делегация :322-326,591-594 | **Прямой** (опц. срез): оба могут править `release_held`/`execute`. | **R3 первым**; R4 try_lock+RECHECK — после, только `!behind` ветка, не задевая behind-делегацию. |
| `queue/behind.rs` | не трогается (стыковка прозрачна) | воркер/submit :560-759,828-842 | R3 может трогать behind. R4 не меняет behind. | R3; R4 после, регрессия `behind::queued()` stamp. |
| `shadow.rs` / `descriptor/host.rs` | не трогаются (A9 SKIP) | `card_dirty`/`sync_card_tables` могут быть в R3 | нет | — |

**Рекомендация по сериализации:** R3 (submit-цикл) → R4-A4-гигиена `bury` (host.rs) → R4-A4 опц. try_lock (queue.rs, только non-behind). A9 не вносит правок → конфликтов нет. Все R4-правки под `VICTORY_OPT_RELEASE_HELD` с откатом; `bury_lag`, behind-делегация, `SendPreludeBundle`, sync_bake/Copy Engine, upq-запрет, partial-mip guard — **неприкосновенны**.
