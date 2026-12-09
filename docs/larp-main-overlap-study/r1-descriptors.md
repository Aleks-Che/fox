# R1 — Дескрипторы: A6 «LARP_OPT_VIEW_MIRROR» и B7 «LARP_DESCRIPTOR_STRIPES»

- **Дата:** 2026-12-09. **База:** ветка `windows10`, HEAD `20f98d4`. **Форк:** `larp-main/` (read-only, gitignored).
- **Статус:** только анализ. Исходники не изменялись, git-операций и cargo-сборок не было. Единственный созданный файл — этот отчёт.
- **Метод:** все номера строк сверены с текущим диском (номера из аудита `docs/larp-main-audit-report.md` местами устарели/неточны — корректировки помечены «⚠️ аудит»).
- **Правило вердикта:** приоритет larp только если его механизм объективно лучше для нашей архитектуры; иначе оставляем наше. Комплементарные срезы можно добавлять. Каждое runtime-изменение — с env-флагом отката.

---

## 1. Резюме вердиктов

| Фича / срез | Вердикт | Брать? | Флаг отката / дефолт |
|---|---|---|---|
| **A6.1** per-slot `null_kind` (пропуск повторного `null_for` того же вида) | **LARP-BETTER** (механизма у нас нет; повторные driver-вызовы на каждой `later`-записи буферного view подтверждены) | **Да**, адаптировав классификацию под наш `null_for` (5 видов, не 7) | `VICTORY_OPT_VIEW_MIRROR=0` (дефолт ON, как у larp; консервативная альтернатива — OFF до рига) |
| **A6.2** теневые `strides` (пропуск no-op WC-записи) | **OURS-BETTER** (наш `CardTable.shadow` уже делает это + dirty-pages + DEFAULT-VRAM-зеркало + таблица addresses) | **Нет** | не нужен (card-копия уже гейтится `VICTORY_CARD_TABLES=0`) |
| **A6.3** lock-free битсет `is_buffer` поверх `Mutex<BTreeSet>` | **OURS-BETTER** (наши `buffers`/`changed` — сам по себе lock-free `Slots`, локов нет вообще) | **Нет** | не нужен |
| **B7** `Stripes` — хэш-маппинг per-slot локов `made` + cache-line padding | **LARP-BETTER** (наш `index % 512` без padding объективно хуже под stride-конкуренцией; бенчмарк уже есть) | **Да**, как opt-in режимы; mode 0 = наш текущий маппинг байт-в-байт | `VICTORY_DESCRIPTOR_STRIPES=0\|1\|2` (дефолт **0**; промоушен в 2 после бенчмарка + рига) |

**Итого к внедрению:** 2 среза (A6.1 и B7), оба в `crates/victory-gpu/src/descriptor/host.rs`, один новый файл `descriptor/host/stripes.rs`. Суммарно ~350–400 строк. Кэш шейдеров не затрагивается (`victory-shader` не трогаем → Cache: NONE, 25 789 целы).

**Ключевые корректировки аудита:**
1. ⚠️ **B7 цель — `Made.locks`, а не `kept`.** Аудит (B7, «Куда к нам») указывает `self.kept[index] per-slot Mutex, replace_kept_ref, eviction/try-lock пути`. Фактически: `kept` у нас **уже per-slot** (один `Mutex` на слот, `host.rs:244, 2797`) + lock-free тень `kept_raw` (`:248`). Шардированные 512 локов — это `Made.locks` для записей `made` (`:159-188`). `try_lock` в нашем descriptor-коде **нет вообще** (0 хитов по `crates/victory-gpu/src/descriptor/`).
2. ⚠️ **A6 «бьёт по mk_lmiss=71.1ms» — неточная атрибуция.** `mk_lmiss`/`mk_lhit` у нас — бакеты **ListViews/табличного** пути (`draw.rs:71-75`, зарядка `:5760` — hit/miss TLS-кэша `make_listed_into`, `:5838` — `make_at_into` динамических слотов). Title-slot `null_for` (цель larp-механизма) живёт в `mirror` (`host.rs:6073`) и в этих бакетах не учитывается. Выигрыш A6.1 реален, но его надо мерить по title-write пути (счётчик пропусков + `api`/`state`), а не по `mk_lmiss`.
3. ⚠️ **Наш `kept_raw` лучше larp-овского `keep`.** larp `keep` (`larp descriptor/host.rs:1484-1497`) **всегда** берёт per-slot mutex и делает `mem::replace` + COM-retire; его `skip_keep_none` (`:1988-1990`) частично компенсирует это. Наш `replace_kept`/`replace_kept_ref` (`:5289-5324`) сначала проверяют `kept_raw` без лока (`keeps`, `:5280-5284`) — повторная запись того же ресурса (в т.ч. `None`) уже не берёт лок и не трогает COM-refcount. Поэтому от larp-среза A6.1 нам нужен **только пропуск driver-вызова `null_for`**, а не пропуск `keep`.

---

## 2. Фича A6 — `LARP_OPT_VIEW_MIRROR`

### 2.1. Механизм larp (точные символы/строки)

Флаг: `larp-main/crates/larp-gpu/src/perf_flags.rs:39-42` — `opt_view_mirror()`, `OnceLock<bool>`, дефолт ON, выключение `=0`/`=off` (с trim, `flag_on` `:19-24`).

**Срез 1 — `null_kind`:**
- Константы `NULL_KIND_{OTHER,CBV,BUF_SRV,BUF_UAV,DEFAULT_SRV,BUF_UAV_RAW,BUF_UAV_FLOAT}` — `descriptor/host.rs:30-36`. `OTHER=0` = «не null ИЛИ texture-specific null» (никогда не пропускается).
- Классификаторы `null_kind_for(view)` `:38-48` и `null_kind_buf_uav(view)` `:53-61` (различает raw / typed-float / typed-uint через `null_uav_buffer_raw` `:4039-4041` и `null_uav_format` `:4027-4032`).
- Поле `null_kind: Box<[AtomicU8]>` `:90`; инициализация `:545-547`: `DEFAULT_SRV` для view-хипа, `OTHER` для sampler (стартовый null — `fill_null` `:595-629`).
- **Все пути записи** (все под stripe-локом слота):
  - `unmake` `:1248-1269`: после `null_for(&view)` → `store(null_kind_for(&view))` `:1259-1260`; если запись умерла → `null_view` + `DEFAULT_SRV` `:1263-1265`. Вызывается только из `unmake_shown` `:1198-1222` под stripe `:1200`.
  - `make_from` `:1670+`, ветка «record не называет view» (`prev_made != 0`): `store(DEFAULT_SRV/OTHER)` `:1808-1811` перед `make_null`.
  - `make_from`, null-ветка `:1956-1971`: `wanted = null_kind_for(&view)`; **skip** при `opt_view_mirror() && prev_made == 0 && wanted != OTHER && null_kind[index] == wanted` `:1959-1963` → `skip_keep_none = true` (пропускаются **и** `null_for`, **и** `keep(index, None)` `:1988-1990`); иначе `null_for` + `store(wanted)` `:1966-1967`. Если `kept.is_some()` → `store(OTHER)` `:1970`.
- **Единственный читатель** — load `:1962`, тоже под stripe. Инвалидация: любая смена дескриптора слота обновляет kind атомарной записью под тем же stripe → `Relaxed` достаточен.

**Срез 2 — `strides_held`:**
- Поле `:116`, аллокация только при `opt_view_mirror() && strides.is_some()` `:555-560`, длина `min(count, SLOT_STRIDES_COUNT=1<<21)`.
- `note_buffer` `:1322-1390`: `write_wc = held.swap(stride_val, Relaxed) != stride_val` `:1347-1353`; WC `write_volatile` только при `write_wc` `:1354-1358`. Swap — всегда RMW; пропускается только сама WC-запись.

**Срез 3 — `is_buffer`:**
- Поле `Box<[AtomicU64]>` `:131`, аллокация `count.div_ceil(64)` `:564-566`.
- `note_buffer`: ранний выход **без локов** `buffers`/`changed`, если `opt && stride.is_none() && бит не установлен` `:1362-1370`; иначе под `buffers.lock()` — `fetch_or`/`fetch_and` бита `:1373-1381`, insert/remove в `BTreeSet` `:1376/1382`, при смене членства — `changed.insert` `:1384-1389`.
- Контекст: у larp `buffers: Mutex<BTreeSet<u32>>` `:128`, `changed: Mutex<HashSet<u32>>` `:134` — битсет является **тенью над мьютексами**, а не заменой.

### 2.2. Наша текущая реализация (точные символы/строки)

Всё в `crates/victory-gpu/src/descriptor/host.rs` (446 KB монолит), если не указано иное.

- **`HostHeap`** `:192-318`. `made: Made` `:218`; `quick: Vec<AtomicU64>` `:221` (lock-free fast-path mirror, флаг `quick_mirror()` `:7921-7924`, `VICTORY_QUICK_MIRROR=0`); `kept: Box<[Mutex<Option<ID3D12Resource>>]>` `:244` (per-slot!); `kept_raw: Box<[AtomicUsize]>` `:248`; `strides/addresses: Option<Arc<CardTable>>` `:275-278`; `slot_kinds: Box<[AtomicU8]>` `:281` (`KIND_TEX/KIND_PLACED` `:325-326`); `buffers: Slots` `:286`, `changed: Slots` `:289`; `queue_marks: Arc<QueueMarks>` `:299` (`VICTORY_QUEUE_MARKS=0` `:1660-1663`); `tabled: Vec<AtomicU32>` `:312`.
- **`Slots`** `:77-149` — lock-free битсет (`put` = `fetch_or` `:86-90`, `remove` = load+`fetch_and` `:93-99`, `take`/`partition`/`selected`). Комментарий `:74-76`: «no lock (a pass … under its lock kept everyone … waiting for 5 ms)». **Это структурная замена larp-среза 3.**
- **`Made`** `:159-188`: `keys: Vec<AtomicU64>` (Acquire/Release `:179/185`), `locks: [Mutex<()>; 512]` `:161, 165`, **маппинг `index % 512`** `:175`, массив **без cache-line padding**. Единственный аксессор `Made::lock` — все 10 путей берут лок только через него (см. §3.1).
- **`CardTable`** `:339-502`: `shadow: Box<[AtomicU32]>` `:349` (комментарий `:346-348`: «Normal-RAM shadow … avoiding redundant WC writes, atomic dirty-bitmap RMWs, and submission preludes … `0 -> 0` for CBVs, nulls, and texture descriptors»); `write_u32` `:433-444` — **load-compare-store, при равенстве return без WC-записи и без `mark_dirty`**; `write_u64` `:447-467` (то же для таблицы addresses); `dirty`-битмап 4 KiB страниц `:350, 417-430`; `drain_dirty_spans` `:469-501`; `sync_card_tables` `:514+` (копия dirty-страниц в DEFAULT VRAM перед сабмитом). **Это структурная замена larp-среза 2, богаче.**
- **`note_buffer`** `:4541-4641`: `buffers.put/remove` и `changed.put` — **без локов** `:4631-4639`; `write_stride` `:4646-4652` → `CardTable.write_u32` (shadow-skip); `write_address` `:4657-4663`. Локи `placed` `:4592` и `textures` `:4623` берутся **условно**, под защитой `slot_kinds` `:4561-4573`, `tabled_lately` `:4580`, `queue_marks`. Все вызовы — под `made.lock(index)` вызывающего (`:3991 show_later`, `:4216 publish_uploaded_slot`, `:5962/5965/5974 mirror`).
- **`mirror`** `:5913-6087`: quick fast-path `:5945-5951`; `made.lock` `:5952`; `later = !for_draw && (view.is_buffer() || waiting.is_some())` `:5983`; `made.set(index, if later {0} else {key})` `:6057`; **null-ветка `:6072-6075`: `null_for(&view, self.at(index))` вызывается БЕЗ какой-либо проверки вида** — в т.ч. на каждой повторной записи буферного view (`later`, `made=0`, `quick=0` → каждый раз полный путь под локом); `put(index)` `:6077-6079` (копия staging→слот); `keep(index, kept)` `:6081` (kept_raw-guard).
- **`null_for`** `:8104-8153` — **настоящие D3D12 driver-вызовы**: `CreateConstantBufferView` `:8131`, `CreateShaderResourceView` через `null_buffer_view` `:8197-8216` (raw R32_TYPELESS) и `null_like` `:8220+` (texture-specific, по dimension), `CreateUnorderedAccessView` `:8146-8152`. **Буферный UAV-null у нас всегда один: typed `R32_UINT` BUFFER** `:8135-8140` (в отличие от larp `null_uav_buffer_desc` `:4048+`, различающего raw/float/uint). Дефолтный null — `null_view` `:8249-8267` (2D R8G8B8A8_UNORM SRV).
- **`make_null_inner`** `:5169-5196` / **`make_null_into`** `:5133-5167`: `CopyDescriptorsSimple` из статических `null_descriptors()` `:2933-2985` (`NULL_RUN=16` `:2916`, коалесинг серий) — **уже дешевле**, чем larp `make_null` `:1425-1437` (тот зовёт `null_view` = CreateSRV).
- **`unmake`** `:4340-4361` (`streaming_fallback` `:909-939` → neutral/null_like), **`unmake_neutral`** `:4366-4387`, **`unmake_stale`** `:4392-4402` (берёт `made.lock(slot)` **после** `drop(held)` — «one lock at a time», комментарий `:5973`).
- **`make_at_inner`** `:4757-4785` — **динамические** слоты таблиц; `null_for` `:4764` при неудаче `make_twinned_ex`. Это путь `mk_lmiss` (`draw.rs:5837-5838`).
- **`write_constant_slot`** `:5693-5749`: реальный CBV + `made.set(index, 0)` `:5706` + `quick=0` `:5707-5709`; лок `made` берётся только при `release_stale_slots_on()` `:5704`.
- **`ListViews`** `:9420-9473` (TLS, `SLOTS=65536` `:9436`, `BUFFER_SLOTS=32768` `:9435`, epochs) и **`raw_view_cached_gpu`** `:6341-6450` (TLS `RAW_CACHE_SLOTS=256` `:6297`) — **другие срезы** (list-кэш и raw-дескрипторы), A6 их не касается.
- Конструктор `HostHeap::new` `:2774-2827` (`made: Made::new(room)` `:2791`, `kept`/`kept_raw` `:2797-2798`, `fill_null` `:2833`), `room = count+extra` при adaptive split `:2771-2772`.

### 2.3. Сравнение и вердикты по срезам

#### Срез 1 — `null_kind`: **LARP-BETTER, брать (адаптируя)**

- **Делаем ли мы повторные D3D12-вызовы для null-вьюх того же вида? ДА.** Горячий сценарий: тайтл многократно пишет буферные view в одни и те же title-слоты → `mirror(for_draw=false)` → `later=true` → `made=0/quick=0` → каждый вызов берёт `made.lock` и зовёт `null_for` (`:6073`) = `CreateShaderResourceView`/`CreateUnorderedAccessView`/`CreateConstantBufferView`. Ни quick-кэш (`quick==0`), ни `kept_raw` (он про `keep`, не про дескриптор) это не отсекают. У larp тот же сценарий отсекается атомарным kind-зеркалом (`:1959-1964`).
- **Что именно лучше:** larp пропускает driver-вызов (микросекунды + внутренний лок драйвера) при бит-идентичном результате. Семантика слота не меняется. Для нашей архитектуры выигрыш **меньше**, чем оценивал аудит (наш `keep(None)` уже lock-free через `kept_raw`, `make_null` уже copy-based), но сам пропуск `null_for` — реальный незакрытый срез.
- **Адаптация (не diff!):** наш `null_for` порождает **5** классов эквивалентности дескрипторов, а не 7: `OTHER` (не-null / texture-specific null через `null_like`/`null_uav_desc`), `CBV` (zero-desc), `BUF_SRV` (raw null), `BUF_UAV` (единый typed R32_UINT — формат/raw у нас не варьируются), `DEFAULT_SRV` (`null_view`). Классификатор обязан повторять **наши** match-ветки `null_for` `:8108-8134` (буферность через `resource::buffer_bytes` / `desc[1]==1` / `resource[0]==1`). Texture-specific nulls → `OTHER` (никогда не пропускаем) — как у larp.
- **Наше отличие, которое надо учесть:** `null_for` пишет в `self.at(index)` = thread-local staging (`staged()` `:6460`), затем `put(index)` `:5809-5811` копирует staging→слот. **Пропуск `null_for` обязан пропускать и `put`**, иначе в слот уедет устаревшее содержимое staging. У larp staging нет (`null_for` пишет прямо в `cpu(index)`), поэтому в его коде этой пары нет — это наша адаптационная ловушка №1.
- **Инвариант корректности:** `null_kind[i]` описывает текущий дескриптор слота, когда `made[i]==0`; при `made[i]!=0` kind=`OTHER`. Skip только при `shown==0 && wanted!=OTHER && kind==wanted`. Каждый писатель дескриптора title-слота обязан обновлять kind (полный список — §4.1).

#### Срез 2 — теневые strides: **OURS-BETTER, не брать**

- **Есть ли у нас WC-flush при повторной записи того же stride? НЕТ.** `CardTable.write_u32` `:433-444`: shadow-load, при равенстве — return **до** WC `write_volatile` и **до** `mark_dirty` (т.е. пропускается ещё и атомарный RMW dirty-битмапа, и prelude сабмита). Это ровно механизм larp `strides_held` (`:1347-1358`), плюс:
  - наш shadow — **load-compare-store** (в no-op случае дешёвый load), larp — `swap` (всегда locked RMW);
  - покрыта **вторая** таблица `addresses` (`write_u64` `:447-467`), у larp аналога нет;
  - dirty-страницы батчатся и копируются в DEFAULT VRAM (`sync_card_tables` `:514+`) — шейдеры читают из GDDR/L2, а не через PCIe; у larp strides всегда в WC-upload.
- Переносить нечего; наш механизм строго богаче. Флаг `VICTORY_CARD_TABLES=0` (`:330-333`) уже существует для отката card-копии (shadow при этом остаётся).

#### Срез 3 — lock-free `is_buffer`: **OURS-BETTER, не брать**

- **Берёт ли `note_buffer` лок?** Для `buffers`/`changed` — **нет вообще**: это `Slots`-битсеты (`:286-289, 4631-4639`). larp вынужден строить теневой битсет, потому что у него `buffers`/`changed` — `Mutex<BTreeSet>`/`Mutex<HashSet>` (`:128, 134`); его early-return `:1362-1370` экономит **два мьютекса**, которых у нас нет. Наш `note_buffer` условно берёт `placed`/`textures`, но они защищены `slot_kinds`/`queue_marks`/`tabled` — другая ось, уже оптимизированная (не часть A6).
- Структурно наше решение лучше (нет двойного учёта «битсет + дерево», нет рассинхронизации тени и множества). Перенос larp-среза был бы регрессией.

---

## 3. Фича B7 — `LARP_DESCRIPTOR_STRIPES=0|1|2`

### 3.1. Механизм larp

- **`descriptor/host/stripes.rs:1-81` (весь файл):** `Stripes { bits: u32, hash: bool }` `:8-11`; `new(count, mode)` `:13-28`: cap = 6/10/14 для mode 0/1/2 (прочие → 6), `bits = count.min(1<<cap).next_power_of_two().trailing_zeros().clamp(6, cap)`, `hash = cap != 6`; `len()` `:29-31`; `at(index)` `:33-39`: при hash — `(index.wrapping_mul(0x9e37_79b1) >> (32-bits))`, иначе `index & 63`. **Mapping фиксируется на жизнь хипа** (doc `:1-7`: «Every reader, writer, eviction check and try-lock must choose the same stripe»). Тесты `:42-81`: границы 64..=16384, разброс регулярных stride (>200 уникальных из 256 при mode 2), mode 0/3/255 → исходный mapping.
- `MadeStripe` `#[repr(align(64))]` `descriptor/host.rs:22-23` — каждый лок на своей cache-line.
- Чтение env **на каждый хип** `:525-529` (`LARP_DESCRIPTOR_STRIPES`, parse, дефолт 0); `made_locks: Box<[MadeStripe]>` `:540`, `stripes` `:541`.
- **ВСЕ пути использования mapping (7 точек, все в `descriptor/host.rs`):**
  1. `unmake_shown` `:1200` (эвикшен по linger);
  2. `apart` `:1233` (try_lock → lock под запись рекорда, `event_record`);
  3. `make_from` `:1697` (основной writer/reader, diagnostics-вариант с `try_lock` `:1706`);
  4. `describe_slot` `:2010` (diagnostics);
  5. `pick_key` `:2051` (diagnostics);
  6. `describe_pick` `:2102` (diagnostics);
  7. конструктор `:540`.
  В `stage.rs`/`descriptor.rs` larp stripes **не используются** (проверено grep по всему `larp-main/crates/larp-gpu/src/descriptor/`).
- `kept` у larp — per-slot `Vec<Mutex<Option<ID3D12Resource>>>` `:95`, **не** шардирован; `keep` `:1484-1497` всегда под локом.

### 3.2. Наша текущая реализация

- **Точный маппинг:** `Made.locks: [Mutex<()>; 512]` (`host.rs:161, 165`), `fn lock(&self, index) = self.locks[index as usize % 512].lock()` `:174-176`. **512 фиксированных мьютексов, modulo, без padding** (соседние локи делят cache-line; бенчмарк прямо это фиксирует: `tools/descriptor_locks.rs:19-21` «the real `Made.locks` array is unpadded»).
- **Все пути `try_lock`/eviction/replace:** `try_lock` в нашем descriptor-коде **нет**. Все взятия `made`-лока — **10 call-site, все через единственный аксессор `Made::lock`**:
  | Строка | Функция | Роль |
  |---|---|---|
  | `:3259` | `release_stale` `:3248` | эвикшен мёртвых записей (окнами, `VICTORY_RELEASE_STALE_SLOTS=1`) |
  | `:3785` | `texture_slot_made_from` `:3767` | проверка «слот сделан из этой записи» |
  | `:3879` | `texture_views_remade` `:3852` | пересоздание view по смене уровней |
  | `:3912` | `texture_slot_gone` `:3906` | эвикшен при unmapped-памяти |
  | `:3983` | `show_later` `:3975` | neutral до аплоада |
  | `:4206` | `publish_uploaded_slot` `:4201` | публикация после bake |
  | `:4259` | `texture_slots_flip` `:4234` | drain отложенных flip |
  | `:4397` | `unmake_stale` `:4392` | эвикшен stale-соседей (после `drop(held)`) |
  | `:5704` | `write_constant_slot` `:5693` | CBV-root запись (условно, под `release_stale_slots_on()`) |
  | `:5952` | `mirror` `:5913` | основной путь (title-write / draw / drain) |
- **Сколько локов:** 512 на хип (независимо от размера), `Made::new(room)` `:2791`. `kept` — per-slot (`count+extra` мьютексов, `:2797`) + `kept_raw` — шардирование ему не нужно.
- **Lock-free обходы, снижающие трафик лока:** `quick`-fast-path в `mirror` `:5945-5951` и `mirror_after` `:4071-4083` (хит без лока); `kept_raw` в `replace_kept*`; advisory-чтения `made.get` без лока (`shows_none` `:6091`, `texture_slot_shows_other` `:3944`). **Но:** записи буферных view (`later`) и CBV-root держат `made=0/quick=0` → **каждая** такая запись берёт `made.lock`. Именно там modulo-512 коллидирует на кратных stride.
- **Бенчмарк у нас уже есть:** `tools/descriptor_locks.rs` (171 строка, коммит `68cc766`, трек T-A3/N15). Standalone `rustc --edition 2024 -O`, **без GPU и файлов игры** `:1-3`. `T=8, N=65536, S=1<<20` `:33-35`; 5 паттернов `:76-95` (pattern 2 — colliding strides); 14 раундов, 2 warmup отбрасываются `:152-168`; `pitch = 64/size_of::<Mutex<()>>()` `:98` — **одинаковый padding у всех режимов, изолирует именно mapping**; CSV `elapsed_ms` + `contended` (failed `try_lock`) `:118-124, 151`. **Mode 0 воспроизводит НАШ маппинг** (512, modulo, `:57-62, 72`), mode 1/2 — хэш larp (`:45-55, 70`). Замер, приведённый в задании/аудите: ~60k failed try_lock на кратных-512 stride против 0 у hash-16384.

### 3.3. Сравнение и вердикт: **LARP-BETTER (mapping), брать как opt-in**

- **Объективно лучше при конкуренции:** наш `index % 512` кладёт все слоты кратного-512 stride в **один** лок; хэш `0x9e3779b1` разбрасывает их по 1024/16384 локам. Бенчмарк (наш, standalone) это уже измерил. Плюс larp-padding (`align(64)`) убирает false sharing, которого у нас нет в mode 0. Семантика идентична: один слот — один лок, сериализация тех же операций.
- **Наше архитектурное преимущество при переносе:** у larp 7 явных точек `stripes.at(index)` — риск «забыть mapping» реален. У нас **единственный choke-point `Made::lock`** — все 10 call-site остаются нетронутыми, рассинхронизация mapping **невозможна по конструкции**. Риск гонок из аудита («все пути обязаны использовать один mapping») к нам почти не применим.
- **Что НЕ меняется:** `kept`/`kept_raw` (per-slot + lock-free тень), `quick`, `Slots`, `CardTable`, `ListViews`, `raw_view_cached` — другие структуры, mapping их не касается. Advisory-чтения без лока от mapping не зависят. Вложенных `made`-локов нет (`unmake_stale` всегда после `drop(held)`, `:5998/6009/6025/6048/6083`) → дедлоков не добавляется.
- **RAM-цена:** mode 1 = 1024×64 B = **64 KiB/хип**; mode 2 = 16384×64 B = **1 MiB/хип** (при `count ≥ 16384`; `Stripes::new` масштабируется вниз для мелких хипов, минимум 64 лока). Хипов у тайтла единицы (view + sampler, реестр `SHADER_HEAPS` `descriptor.rs:132`) → худший случай несколько MiB. На 64 GB RAM несущественно. Mode 0 = текущие ~4 KiB inline.
- **Дефолт:** **0** (как у larp и аудита) — приземление с нулевым изменением поведения; промоушен в **2** после подтверждения бенчмарком и A/B на риге (метрики: `roots`, `api`, submit-спайки; `mk_lhit` у нас TLS-кэш и от mapping почти не зависит — см. корректировку №2). Mode 1 — промежуточный вариант (64 KiB).
- **Валидация без GPU:** **да, бенчмарк уже валидирует ровно кандидатные mapping** (`Mapping::new` совпадает со `Stripes::new` для 1/2 и с нашим 512-modulo для 0). Прогон standalone — это не cargo build/test, разрешён приёмкой. После приземления можно (опционально) добавить в бенчмарк mode 3 = unpadded-512, чтобы отдельно измерить вклад padding; не обязательно.

---

## 4. Дизайн интеграции (одобренные срезы)

Порядок: **сначала B7** (самодостаточный, mode 0 = no-op), **затем A6.1** (независим). Оба правят `descriptor/host.rs` → коммиты сериализовать внутри трека R1.

### 4.1. A6.1 — `VICTORY_OPT_VIEW_MIRROR`

**Файлы:** только `crates/victory-gpu/src/descriptor/host.rs` (+ тесты в нём). Новый файл не нужен (~180 строк в монолите; лимит политики 1 MiB, recalibrate `0de3612`).

1. **Флаг:** `fn view_mirror() -> bool { crate::toggled!("VICTORY_OPT_VIEW_MIRROR") }` рядом с `quick_mirror()` `:7921` (паттерн `switch.rs:24-43`: дефолт ON, `=0` откат, diagnostics-A/B через `ab::bit`).
2. **Константы + классификатор** рядом с `null_for` `:8104`: `NULL_KIND_OTHER/CBV/BUF_SRV/BUF_UAV/DEFAULT_SRV` (5 штук, doc-комментарий с пояснением, почему у нас 5, а не 7 как у larp). `fn null_kind_for(view: &View) -> u8` — **точное зеркало match-веток нашего `null_for`** `:8108-8134`:
   - `View::Constant(..)` → `CBV`;
   - `View::Shader(r, desc)` / `View::Placed(false, res, _)` с буферностью (`buffer_bytes(r).is_some() || desc[1]==1` / `res[0]==1`) → `BUF_SRV`;
   - `View::Unordered(r, _, desc)` / `View::Placed(true, res, _)` с буферностью → `BUF_UAV` (единый, наш null всегда typed R32_UINT);
   - texture-ветки (`null_like` / `null_uav_desc`) и прочее → `OTHER` / `DEFAULT_SRV` соответственно (`_ => null_view` → `DEFAULT_SRV`).
   Буферность определять теми же предикатами, что `null_for` (не `view_elements` — он покрывает не все ветки).
3. **Поле + инициализация:** `null_kind: Box<[AtomicU8]>` в `HostHeap` (рядом с `slot_kinds` `:281`); в конструкторе `:2774-2827`: `(0..if sampler {0} else {room}).map(|_| AtomicU8::new(NULL_KIND_DEFAULT_SRV))` (стартовый дескриптор всех слотов — `null_view` из `fill_null` `:2833/2842`). Хелпер `fn note_null_kind(&self, index: u32, kind: u8)` с bounds-check (`get(index)`), вызовы — под уже взятым `made.lock` вызывающего.
4. **Skip в `mirror`** (null-ветка `:6072-6075`): ввести `let mut skip_put = false;` перед `let kept = match made_view`; в ветке `None =>`:
   ```
   let wanted = null_kind_for(&view);
   if view_mirror() && shown == 0 && wanted != NULL_KIND_OTHER
       && self.null_kind.get(index).is_some_and(|k| k.load(Relaxed) == wanted) {
       skip_put = true;            // дескриптор бит-идентичен: не зовём driver
       NULL_MIRROR_SKIPPED.fetch_add(1, Relaxed);   // diagnostics-счётчик
   } else {
       null_for(&view, self.at(index));
       self.note_null_kind(index, wanted);
   }
   ```
   **`put`-строку `:6077-6079` гейтить `!skip_put`** (ловушка №1: staging). `keep(index, None)` `:6081`, `twin_made_from` `:6080`, `quick_is` `:6082`, `note_buffer` — **без изменений** (kept_raw/clear_twin/shadow и так no-op). Ветки `Some(kept)` / `streaming_fallback` / `show_new_later`-neutral (`:6039`) → `note_null_kind(index, OTHER)`.
5. **Инвалидация во ВСЕХ остальных писателях title-слотов** (чек-лист, каждый под своим `made.lock`):
   - `make_null_inner` `:5169` и `make_null_into` `:5133` → `DEFAULT_SRV` (копия статического `nulls.view`);
   - `unmake` `:4340` → `if kept.is_some() { OTHER } else { null_kind_for(&view) }`; fallback `null_view` `:4352` → `DEFAULT_SRV`;
   - `unmake_neutral` `:4366` → то же (neutral → `OTHER`);
   - `write_constant_slot` `:5693` → `OTHER` (реальный CBV, несмотря на `made=0`);
   - `show_later` neutral-ветка `:4002` → `OTHER`;
   - `publish_uploaded_slot` `:4217`, `texture_slots_flip` `:4292`, `texture_views_remade` `:3886` — при `make(..) == Some` → `OTHER` (при `None` дескриптор не пишется — kind не трогать);
   - `mirror` record-gone `:5958-5962` → через `make_null` → `DEFAULT_SRV` (покрыто п.1).
6. **НЕ трогать:** `make_at_inner`/`raw_at`/`constant_raw_at` (динамические слоты — v1 только title, как у larp), `ListViews`, `kept_raw`, `CardTable`, `quick`, `Slots`, `view_gen`, `SharedTables`, `NARROW_*`, `BarScratch`. Расширение зеркала на динамические слоты (потенциальный срез `mk_lmiss`) — **отдельный будущий трек**, требует инвалидации при reuse слота; сейчас не делать.
7. **Счётчик/лог:** `NULL_MIRROR_SKIPPED: AtomicU64` + строка в frame-rate лог (паттерн `STALE_RELEASED` `:40-41`). GUI-поле — отдельным коммитом по паттерну T-H (опционально).

**Как не задеть инварианты:** skip срабатывает только при `made==0` и точном совпадении вида → в слоте остаётся бит-идентичный дескриптор; `ListViews`/`view_gen`/`SharedTables` не участвуют (mirror title-слотов не трогает TLS-кэш списков); `kept_raw`-путь `keep(None)` не меняется; WC-strides пишутся как раньше (shadow-skip); `NARROW`/барьеры не затрагиваются. `victory-shader` не тронут → кэш цел.

### 4.2. B7 — `VICTORY_DESCRIPTOR_STRIPES=0|1|2`

**Новый файл:** `crates/victory-gpu/src/descriptor/host/stripes.rs` — порт larp-файла (81 строка, `pub(super) struct Stripes`, тесты включены), doc-комментарий адаптировать (`VICTORY_DESCRIPTOR_STRIPES`, «наш `Made::lock` — единственная точка выбора stripe»). Происхождение (Darner/ReVIctory) сохранить в комментарии.

**Правки `descriptor/host.rs`:**
1. `mod stripes; use stripes::Stripes;` — рядом с существующим `mod repoint;` (`:1115`).
2. `#[repr(align(64))] struct MadeStripe(Mutex<()>);` (порт `:22-23` larp).
3. Рефактор `Made` `:159-188` **с сохранением единственного аксессора**:
   ```
   enum MadeLocks {
       Fixed([Mutex<()>; 512]),                       // mode 0: байт-в-байт текущее
       Striped { map: Stripes, locks: Box<[MadeStripe]> },
   }
   struct Made { keys: Vec<AtomicU64>, locks: MadeLocks }
   ```
   `Made::new(count)`: режим читается один раз (`OnceLock<u8>`, `VICTORY_DESCRIPTOR_STRIPES`, parse, всё кроме 1/2 → 0, как larp-овский `unwrap_or(0)` + clamp cap); mode 0 → `Fixed` (текущий `[const { Mutex::new(()) }; 512]`); 1/2 → `Striped { map: Stripes::new(count, mode), locks: (0..map.len()).map(|_| MadeStripe(Mutex::new(()))).collect() }`.
   `Made::lock(index)`: match по `locks` — `Fixed(a) => a[index % 512].lock()`, `Striped{map, locks} => locks[map.at(index)].0.lock()`; poison-handling `unwrap_or_else(|e| e.into_inner())` сохранить. `keys/get/set` — без изменений.
4. **Все 10 call-site (§3.2) остаются нетронутыми** — это и есть защита от «забытого mapping».
5. `#[cfg(test)] fn lock_index(&self, index: u32) -> usize` — для юнит-тестов маппинга без GPU.
6. Debug-лог при создании хипа: выбранный mode и число локов (паттерн `tracing::debug!(count, sampler, …)` `:2742`).

**Дефолт 0**, промоушен в 2 после: (а) standalone-бенчмарк (CSV mode 0 не изменился относительно baseline; mode 1/2 `contended` ≈ 0 на pattern 2), (б) функциональный smoke + A/B на риге. GUI-поле — отдельным коммитом (T-H паттерн), применяется со следующего старта (mapping фиксируется на жизнь хипа).

**Стыковка с инвариантами:** `kept_raw`/`ListViews`/`quick`/`Slots`/`CardTable` не используют `Made.locks` → не затрагиваются. `SharedTables` (draw.rs:7213+) живёт над динамическими слотами (`next`-мьютекс), не над `made` → не затрагивается. `view_gen`/`NARROW` — вне файла. RAM +1 MiB/хип (mode 2) — учтено, несущественно.

---

## 5. Риски и обязательные тесты (юнит, без GPU)

### Риски

| Риск | Срез | Митигация |
|---|---|---|
| Неверная классификация kind → skip оставляет **устаревший дескриптор** (визуальный баг) | A6.1 | Классификатор зеркалит ветки `null_for` 1:1; texture-nulls → `OTHER` (не пропускаются); skip только при `made==0`; юнит-корпус по всем `View`-вариантам; флаг `=0` |
| Пропуск `null_for` **без** пропуска `put` → в слот копируется чужой staging | A6.1 | Единый `skip_put`-флаг гейтит обе операции (§4.1 п.4); код-ревью чек-лист |
| Писатель дескриптора забыл обновить kind → ложный skip позже | A6.1 | Чек-лист из 10 путей (§4.1 п.5); тест-аксессор kind; при сомнениях — `OTHER` (консервативно) |
| Какой-то путь взял лок не по mapping → гонка | B7 | **Невозможно по конструкции:** единственный `Made::lock`, call-site не меняются; тест `lock_index == Stripes::at` |
| Изменение таймингов (padding) вскрывает латентные гонки | B7 | Семантика сериализации та же; concurrency-тест с точной суммой инкрементов; mode 0 = полный откат |
| RAM +1 MiB/хип | B7 | Учтено; mode 1 = 64 KiB; дефолт 0 |
| Ложная атрибуция выигрыша (`mk_lmiss` — табличный путь) | A6.1 | Мерить счётчиком `NULL_MIRROR_SKIPPED` и title-write метриками, не `mk_lmiss` |

### Обязательные тесты (все — без GPU; heap-уровневые — по существующему паттерну `let Some(heap) = HostHeap::new(false, 8) else { return }` `:8988`)

1. **Stripes mapping (порт larp-тестов `stripes.rs:42-81`):** границы `len ∈ 64..=16384` для count `{0,1,63,128,4096,1e6,u32::MAX}` × mode `{0,1,2}`; `at(i) < len`; разброс `>200/256` уникальных для stride-64 при mode 2; mode 0/3/255 → исходный mapping. **Адаптация:** у нас mode 0 в `Made` — 512-modulo, тест `Made::lock_index(i) == i % 512` для mode 0 и `== Stripes::at(i)` для 1/2.
2. **Классификация `null_kind_for` (чистая логика):** корпус `View`-вариантов — Constant → CBV; buffer SRV (Shader/Placed, `desc[1]==1`/`res[0]==1`) → BUF_SRV; buffer UAV (raw/typed/float/uint — **все** → BUF_UAV, отличие от larp задокументировать); texture SRV/UAV всех dimension → OTHER; fallback → DEFAULT_SRV. Аналог larp-тестов `:4336-4345, :4542-4587`, адаптированный к 5 видам.
3. **Skip-предикат (таблица истинности):** `made==0 && kind==wanted && wanted!=OTHER && flag` → skip; любое нарушение → no-skip; `flag=0` → всегда no-skip.
4. **Инвалидация kind:** тест-аксессор + проверки, что `make_null_inner`/`unmake`/`write_constant_slot`-пути выставляют ожидаемый kind (heap-уровень, skip без GPU); чистый логический тест «kept.is_some → OTHER».
5. **Concurrency B7 (чистый CPU, `Made` без D3D12):** T=8 потоков × N операций по слотам кратного-512 stride, mode 2 → сумма инкрементов `keys` ровно `N*T` (паттерн assert бенчмарка `:144-147`); тот же слот сериализуется.
6. **Flag-off parity:** `VICTORY_DESCRIPTOR_STRIPES=0` → `Fixed`-маппинг идентичен текущему; `VICTORY_OPT_VIEW_MIRROR=0` → поведение mirror не меняется (предикат никогда не skip).
7. **Валидация бенчмарком (не юнит):** `rustc --edition 2024 -O tools/descriptor_locks.rs` → CSV; mode 0 baseline не регрессировал; mode 1/2 `contended` падает на pattern 2. GPU не нужен.

**Средовые оговорки машины** (из `docs/larp-main-plan-execution-status.md:20-22`): полный `cargo test -p victory-gpu --lib` зависает на `watch::tests`/`shadow::land_tests` → прогонять с `-- --skip watch:: --skip shadow::`; предсуществующий фейл `draw::shared_table_tests` (Basic Display Adapter) — не регрессия.

---

## 6. Оценка объёма и пересечения по файлам

| Срез | Файлы | Строк (оценка) |
|---|---|---|
| B7 | новый `descriptor/host/stripes.rs` | ~85 (порт с тестами) |
| B7 | `descriptor/host.rs` (рефактор `Made` + флаг + лог + тесты) | ~100–120 |
| A6.1 | `descriptor/host.rs` (константы/классификатор ~45, поле/init ~12, mirror-skip ~22, инвалидация ~40, флаг/счётчик ~15, тесты ~70) | ~180–200 |
| **Итого** | 1 новый файл + 1 правленый | **~350–400** |

**Пересечения с другими треками:**
- **R2 (A7 `fast_heap_tables`, `draw.rs` `heap_buffers`/`view_shifts`):** файл `draw.rs` — **disjoint** с R1. R2 снижает число вызовов `make_at_into`/`make_null_into`/`mirror_after` (draw.rs:5837/5857/5790/5851) — сигнатуры R1 не меняет → конфликтов нет, эффекты комплементарны.
- **R3/R4 (`host.rs` submit/release):** имеется в виду **корневой** `crates/victory-gpu/src/host.rs` (818 KB) — **другой файл**, не `descriptor/host.rs`. R1 зовёт `crate::host::retire_resource*` (сигнатуры не меняются) → пересечений нет.
- **Внутри `descriptor/host.rs`:** R1 — единственный трек в файле; A6.1 и B7 правят разные регионы (`Made` :159-188 / конструктор :2774+ vs `mirror` :5913+ / `null_for` :8104+), но коммиты сериализовать.
- **`tools/descriptor_locks.rs`:** уже существует (T-A3, `68cc766`) — R1 его **переиспользует**, правки не требуются (опциональное расширение mode 3 — отдельно).
- **`victory-shader`:** не тронут → **Cache: NONE**, кэш 25 789 цел.
- **GUI-лаунчер (T-H, `af598b5`):** 2 новых поля (`VICTORY_OPT_VIEW_MIRROR`, `VICTORY_DESCRIPTOR_STRIPES`) — отдельный коммит в `apps/victory`, вне ядра R1.
