# R5 — Архитектура ключей шейдерного кэша: larp-main против нашей + реестр слотов

Только анализ. Исходники не правились, сборок/тестов не запускалось. Все номера строк
сверены с диском на HEAD `20f98d4` (ветка `windows10`). Форк `larp-main/` read-only.

Инвариант, который держим в уме: кэш **25 789** шейдеров (штамп `t-a42ba4728dacddc4`)
до сих пор не инвалидировался — все 14 коммитов плана не трогали `crates/victory-shader`.
**B1 — единственная фича, которая одноразово сменит штамп.** Ниже — точная цена и что даёт.

---

## 1. Резюме вердиктов

| Фича | Вердикт | LARP-BETTER? | Зависимость | Объём (строк) | Цена кэша |
|---|---|---|---|---|---|
| **B1** трёхуровневый ключ (core/scoped/aux) | **БРАТЬ архитектуру ключей** | **Да** (наш транслятор богаче, но ключ грубее) | — (делать первой) | ~900–1200 новых/изменённых + механический вынос per-program таблиц | **FULL одноразово** (смена штампа) → дальше PARTIAL/NONE |
| **C1** реестр слотов + тест коллизий | **БРАТЬ идею** (тест, не код) | Паритет (у larp просто есть инвентаризация) | нет (интеграционный тест, `src/` не трогает) | ~120–150 (тест) | **NONE** |
| **N25** loop report | **БРАТЬ частично** (только report-буфер) | **Нет** — per-stage лимиты у нас уже есть и лучше (trips-exemption) | B1 (для дешёвого ключа) или `KEYED` | ~250–350 | PARTIAL (новый switch в ключе) |
| **N26** mesh edge flags | **НЕ БРАТЬ** | **Нет** — у нас уже реализовано лучше (безусловный `0x1FF` + тесты) | — | 0 | NONE |
| **B12** Blackwell shadow policy | **БРАТЬ идею per-hash** | Паритет механизма (у нас per-hash, у них replacement-папка) | **B1** (иначе FULL на каждый драйвер) | ~120–200 | PARTIAL (один шейдер) |

**Главный вывод:** ценность larp для нас — **не код транслятора** (наш `opt.rs` 369 KB
против их 74 KB, `lower.rs` сопоставим, у нас есть `lds.rs`/`fold.rs`/`crosslane`, которых
у них нет как отдельных файлов), а **архитектура ключей кэша (B1)**. Переносим именно её.
N26 — ложная потребность (уже сделано). N25 — наполовину уже есть. B12/C1 — дешёвые
точечные улучшения поверх B1.

---

## 2. B1 — механизм larp целиком, наш текущий ключ, сравнение, цена

### 2.1. Как устроен larp (символы/строки)

**Реестр в `larp-shader/src/lib.rs`:**
- `:47–54` — 8 констант `SCOPED_*` (`include_str!`): `alike.rs`, `own_bits.rs`,
  `rayquery.rs`, `sites/plan.rs`, `bitcode/pairs.rs`, `intersect.rs`, `lower/perm.rs`,
  `counted.rs`. Это **подсистемы**, которые нужны не всем программам.
- `:68–98` — `pub fn sources() -> &'static [&'static str]`: **27 core-файлов**
  (`bvh, dxbc, dxil, emit/{bitcode,bitcode/opt,by_hash,container,halves,lower,made,mod,
  sampler,shader,sites,threading,wave}, gfx10/{fields,mod,opcodes,sp3}, io, ir, lib,
  native, resource, spill, structure`). Это «ядро», которое исполняет `emit::translate`.
- `:102–113` — `scoped_sources()`: те же 8 `SCOPED_*`.
- `:119–127` — `aux_sources()`: **5 файлов** (`emit/buffer_tests.rs`, `emit/host.rs`,
  `emit/rect.rs`, `emit/validator.rs`, `ir/tests.rs`) — **не исполняются** `translate`.
- `:131–136` — `SWITCHES`: ровно **4** (`LARP_LOOP_REPORT`, `LARP_MESH_EDGE_FLAGS`,
  `LARP_SHADER_LOOP_LIMIT`, `LARP_SHADER_OPT`).
- **Данные per-hash** (`emit/by_hash/*.rs`, `emit/sites/table.rs`) **не входят ни в один
  из трёх списков** — они ключуются per-program через `rules_for`.

**Глобальный ключ — `larp-gpu/src/shader_cache.rs:50–95` `build()`** (runtime `OnceLock`):
хэширует `sources()` + `include_str!("shader_cache.rs")` (кодировка записи) + `loop_limit`
+ `view_heap_limit`/`view_title_limit` + `host_uses_wave32` + `host_float_bits` +
`host_nvidia` + все `SWITCHES` (имя=значение) + `shader_opt`. **Никакого обхода каталога.**
build.rs у larp-gpu (`build.rs:1–23`) компилирует только D3D12MA — **штампа сборщика нет**,
идентичность транслятора целиком runtime.

**Per-program ключ — `emit/by_hash.rs:506–521` `rules_for(container) -> [u8;32]`:**
1. `Container::parse` → `hash(&c)` (BLAKE3 контейнера, первые 8 байт как `u64`).
2. `translated_program(&c)` (`emit/mod.rs:399`) → `NativeProgram` (stage/threads/wave64/code).
3. `rules(&c)` → `Rules` из `TABLE` (по ключу DXIL-части).
4. `rules_digest_with_scoped` (`:549–696`) кормит BLAKE3 **только то, что применимо**:
   - теги 1–7: `CODE`-замены (`:577`), `TABLE` (`:589`), `WHOLE`-правило (`:602`),
     lowering-списки (`:614`), `IDLE_LDS_READS` (`:639`), `STRIPPED_GONE` (`:643`),
     сайты `sites::feed` (`:648`);
   - теги 11–17: **scoped-дайджесты** подсистем, но **только при гейте**:
     `rayquery`+`sites/plan` при наличии сайта (`:654`), `alike` при `l.alike` (`:659`),
     `own_bits` при `tag13_gate` (wave64 CS >32 потоков на wave32-хосте, `:490/664`),
     `pairs` при `Rule::LanePairs` (`:669`), `intersect` при `features.bvh` (`:680`),
     `perm` при `features.perm_or_indexed_vgpr` (`:685`), `counted` при
     `features.backward_branch || has_site` (`:690`).
   - `features` = `gfx10::scan_features(&p.patched_code())` (`:677`) — **скан кода**,
     а не хэш всего файла.
5. Если ничего не применимо → `NO_RULES = [0;32]` (`:444/695`).

**Как запись ключуется — `shader_cache.rs:112–208`:**
- `translation()` (`:112`) передаёт в `cached()` и `build()`, и `rules_for(container)` (`:124`).
- `KEYED: usize = 32+1+1+32 = 66` (`:160`): build(32) + wave32(1) + diagnostics(1) + rules(32).
- `cached()` (`:168`) склеивает `[build, wave32, diagnostics, rules, container]` (`:178`),
  конвертер `Translate::convert` режет `&input[KEYED..]` (`:152`).
- Папки-штампа **нет**: все трансляторы живут в одной папке, различаются байтами ключа.

**Тест-доказательство partial invalidation — `shader_cache.rs:472–541`
`scoped_rules_invalidation_preserves_unaffected_cache_entries`:**
4 контейнера-«bucket» (rayquery/alike/own-bits/plain), 4 разных `rules`-дайджеста.
- cold pass → 4 miss (`:525`); warm pass → 0 miss (`:527`).
- для каждого из 3 scoped-bucket: флип одного байта его `rules` → **ровно 1 miss**,
  остальные 3 warm (`:530–536`); повторный прогон с тем же мутированным rules → 0 miss.
- aux-only правка (не меняет ни `build_digest`, ни `rules`) → **0 miss** (`:539`).

**Тест полноты покрытия — `larp-shader/tests/sources.rs`** (интеграционный, **не в `src/`**,
чтобы правка теста не меняла ключ):
- `:69` `sources_holds_every_source_but_the_data_entries_once` — каждый `.rs` файл `src/`
  ровно в одном из {core, scoped, aux}, данные `by_hash/*`/`sites/table.rs` — ни в одном;
  `test_only`-модули (`#[cfg(test)] mod x;`) не в core/scoped.
- `:139` `core_reaches_scoped_only_at_known_sites` — core ссылается на scoped только в
  перечисленных местах (список `expected_refs`), иначе «audit cache keys!».
- `:298` `only_modules_declared_for_tests_are_left_out`.
- `by_hash.rs:787` `scoped_and_core_sources_are_disjoint...`, `:942`
  `flipping_each_scoped_digest_changes_only_matching_programs` (8 bucket, ожидаемые
  индексы изменений `:982`), `:760` `tables_name_each_program_once`.

### 2.2. Наш текущий ключ (символы/строки)

**Два сборочных指纹а, оба обходят ВЕСЬ каталог:**
1. `crates/victory-shader/build.rs:34–65` `main()`: `files(&src)` собирает **все `.rs`**
   (`:9–21`, без исключений), FNV-1a по имени+длине+байтам → `VICTORY_SHADER_SOURCE_HASH`
   (`:62`); попутно сканирует строки `"VICTORY_*"` → `VICTORY_SHADER_SWITCHES` (`:64`).
2. `crates/victory-gpu/build.rs:23–65` `main()`:
   - `:28–32` базовый список `[victory-shader/Cargo.toml, src/shader_cache.rs, rust-toolchain.toml]`;
   - `:33–35` `files(&source)` — **весь каталог `victory-shader/src`** (рекурсивно, `:12–21`);
   - `:37–50` BLAKE3 по имени+длине+байтам (CR вырезан) **каждого** файла;
   - `:52–61` срез `Cargo.lock` через `built_from` (`lockfile.rs:54–79`) — только зависимости
     `victory-shader`;
   - `:63` `VICTORY_TRANSLATOR=<hex>`; `:64` `precompile()` — **пул N24 уже здесь**
     (`:95–145`, `VICTORY_DXC_JOBS`, largest-first `:87–91`, детерминированный порядок `:128–129`).

**Runtime ключ — `victory-gpu/src/shader_cache.rs`:**
- `:28–30` `translator_stamp() = "t-" + env!("VICTORY_TRANSLATOR")[..16]` → **папка** кэша
  (`:38` `dir.join(translator_stamp())`). Это наше отличие от larp: у нас папка-штамп,
  чтобы старые записи можно было идентифицировать и чисто удалить.
- `:75–130` `KEYED: [&str; 54]` — switch'и, выбирающие форму трансляции.
- `:147–217` `build()`: `FIXED` OnceLock = `VICTORY_TRANSLATOR` + `loop_limit` + `group_sync`
  + все `KEYED` (имя=присутствие=значение, `:134–141`) + точечные `EARLY_DEPTH/NAN_SCRUB/
  SAMPLED_MARKS/BVH_NO_HIT/PORT_CBV` + `shader_opt`; затем BLAKE3(`fixed` + `particle_knee`
  + `host_settings()[5]`). **Per-program дайджеста НЕТ.**
- `:238–252` `host_shader`: `with_program(&blake3(container)[..16], || translate(c))`.
- `:277–332` `cached()`: `input = [build(32), container]` (`:283`), `Translate::convert`
  режет `&input[32..]` (`:270`). **KEYED = 32**, не 66.
- `:657–714` `every_switch_of_the_translator_is_in_the_key` — тест полноты switch'ей
  (`KEYED` + `ELSEWHERE` + `NOT_TRANSLATION` покрывают все `VICTORY_SHADER_SWITCHES`).

**Наш per-program механизм — ЕСТЬ, но рассыпан по core-файлам (не вынесен в данные):**
- `emit/mod.rs:1442–1505` `wide_by_default(digest, threads)`: таблицы `GROUPS_OF_64[17]`,
  `GROUPS_OF_128[1]`, `GROUPS_OF_512[1]` (`[[u8;16]]`).
- `emit/mod.rs:760–770` `known_write_only_kernel(digest)`: 6 дайджестов.
- `emit/mod.rs:1554` `UNFOLDED_BY_DEFAULT = ["lightAtlas"]`, `:1556` `fold_named` (по тексту
  в контейнере), `:702–703` гейт `water_tile_append` (`c.digest == CONTAINER_ID`).
- `emit/lower/analysis.rs:259–267` `FACE_PROGRAMS[25]`, `:329–336` `WIDE_SKIP_DEFAULT[20]`,
  `:362` `LAST_RESORT_DEFAULT[1]`, `:390–419` `lds_bounds_exempt`/`exempt_list` (env-списки),
  `:293–318` `with_program` (thread-local 16-hex).
- `emit/water_tile_append.rs:8–12` `CONTAINER_ID`/`PROGRAM_ID`/`PROGRAM_BYTES` — **1 программа**.
- **`rules_for` у нас НЕТ.** Аналога `emit/by_hash.rs` как отдельного модуля нет — таблицы
  inline в `mod.rs`/`analysis.rs`, которые **входят в core-хэш**. Следствие: правка любого
  per-program правила (даже одного хэша в списке) меняет `mod.rs`/`analysis.rs` →
  `VICTORY_TRANSLATOR` → **инвалидация всех 25 789**.

**Потребители ключа (что ещё сменится одноразово при B1):**
- `pipeline/known.rs:445–456` `fingerprint()` включает `shader_cache::translation()` →
  имя папки driver-cache. (`:463–474` `made_for()` транслятор НЕ включает.)
- `pipeline/manifest.rs:465` identity манифеста (N18) включает `translation()` →
  warm-manifest пересоберётся одноразово (принято ранее).
- `pipeline/library.rs:762–782` `name()` хэширует **байты кода** шейдеров; `pipeline/host.rs:916`
  включает байты rect-GS → правки `rect.rs` само-инвалидируются на уровне pipeline-library
  (важно для aux-классификации `rect.rs`, см. §3).

### 2.3. Честное сравнение

| Аспект | larp | наш | Кто лучше |
|---|---|---|---|
| Гранулярность ключа | core/scoped/aux + per-program `rules_for` | весь каталог → один глобальный хэш | **larp** |
| Правка теста | aux → 0 miss | тест в `src/` → FULL | **larp** |
| Правка per-program правила | данные `by_hash/*` → только эта программа | inline в core → FULL | **larp** |
| Правка scoped-подсистемы | только программы с гейтом → PARTIAL | FULL | **larp** |
| Богатство транслятора | `opt.rs` 74 KB | `opt.rs` 369 KB, `lds.rs` 157 KB, `fold.rs` 67 KB | **наш** |
| Механизм switch'ей | 4 `SWITCHES` | 54 `KEYED` + `ELSEWHERE` + `NOT_TRANSLATION` + тест полноты | **наш** |
| Папка-штамп | нет (общая папка, ключ в байтах) | есть `t-<hash>` (чистое удаление старых) | **наш** (сохранить) |
| Per-stage loop limits | есть (`lower.rs:15100`) | есть + trips-exemption (`lower.rs:15038`) | **наш** |
| Mesh edge flags | opt-in switch (`0x3FF`/`0x1FF`) | безусловно `0x1FF` + тесты | **наш** |

**Вердикт B1: LARP-BETTER именно архитектура ключей.** Наш транслятор объективно богаче и
местами впереди (N25/N26 уже сделаны лучше), но **ключ грубее**: любая правка, включая
тесты и одно per-program правило, стоит FULL-инвалидации 25 789. larp решает это
трёхклассовым реестром + per-program `rules_for`. **Берём архитектуру, не код.**

### 2.4. Точная цена инвалидации и что сохраняется

**Цена (одноразово):**
- Сам перенос реестра меняет `build()`/`VICTORY_TRANSLATOR` → **штамп `t-a42ba4728dacddc4`
  сменится** → все **25 789** записей текущего кэша не читаются (холодный прогрев на 4080 Super).
- `pipeline/known.rs:fingerprint()` сменится → driver-cache папка новая.
- `pipeline/manifest.rs` identity сменится → warm-manifest (N18) пересоберётся одноразово.
- Это **та же цена**, что уже принята для N18; B1 просто делает её последней FULL-ценой.

**Что сохраняется (не инвалидируется):**
- Старая папка `t-a42ba4728dacddc4` **остаётся на диске** (мы не удаляем) — откат возможен
  возвратом старого сборщика; `victory caches --delete` уже умеет чистить.
- Байты самих трансляций не меняются (мы не трогаем логику `translate`) — меняется только
  **ключ**. После прогрева новый кэш побайтово эквивалентен старому по содержанию DXIL.
- Все будущие правки транслятора становятся PARTIAL/NONE (см. §3 дизайн).

---

## 3. Дизайн интеграции B1

### 3.1. Классификация НАШИХ 67 файлов `victory-shader/src`

Всего 67 `.rs` (11 корневых + 4 `gfx10` + 37 `emit` + 2 `emit/bitcode` + 11 `emit/lower`
+ 1 `valu_tests/cost_checks` + 1 `wave64_tests/lockstep_tests`).

**AUX (27) — не исполняются `emit::translate`, не хэшируются:**
- *Тестовые модули (24), объявлены `#[cfg(test)]`/`cfg(all(test,windows))`:*
  `emit/{census_tests, folded_join_tests, crosslane_tests, cube_lod_tests, diff_tests,
  dims_tests, ds_permute_tests, filter3d_tests, intersect_tests, lds_loop_tests,
  lds_sub_tests, permlane_tests, sample_offsets_tests, probe_tests, size_tests,
  valu_tests, water_tiles_tests, waterfall_tests, wave64_tests, folded_tests}.rs`,
  `emit/valu_tests/cost_checks.rs`, `emit/wave64_tests/lockstep_tests.rs`,
  `emit/lower/{tests, buffer_store_tests}.rs`.
- *Не-тестовые aux (3):* `emit/host.rs` (D3D12-раннер + `hardware_adapter`, не translate;
  скомпилирован в prod на Windows через feature `host`, `victory-gpu/Cargo.toml:48`, но
  вывод трансляции не меняет), `emit/validator.rs` (обёртка валидатора, только тесты),
  `emit/rect.rs` (`rect_list_gs` — отдельный вход, **не** `translate`; его байты входят в
  `pipeline/library.rs:name()` через `pipeline/host.rs:916` → само-инвалидируется).
- *Спорный aux:* `emit/bitcode/census.rs` — только диагностика (`VICTORY_SHADER_CENSUS`,
  в `NOT_TRANSLATION`), теги не меняют DXIL (`bitcode.rs:480–486`). Можно aux; **консервативно
  оставить core** на первом шаге.

**SCOPED (предлагаемые 9) — per-program гейт, дайджест только для подходящих программ:**
| Файл | Гейт (аналог larp-тега) |
|---|---|
| `emit/own_bits.rs` | wave64 CS, threads>32, host wave32 (larp tag13, `by_hash.rs:490`) |
| `emit/intersect.rs` | код содержит `image_bvh_intersect_ray` (larp tag15, `features.bvh`) |
| `emit/lower/pair.rs` | lane-pair форма (wave64 CS на wave32, `VICTORY_WAVE_PAIR`; larp tag14) |
| `emit/water_tile_append.rs` | `c.digest == CONTAINER_ID` — **ровно 1 программа** (идеальный scope) |
| `emit/lower/cube_array.rs` | cube-array sampling инструкции |
| `emit/lower/minmax.rs` | minmax/med3 rewrites (`cost`-гейт) |
| `emit/lower/round16.rs` | round16 инструкции |
| `emit/lower/buffer_store.rs` | buffer-store инструкции |
| `emit/lower/memory.rs` | доступ к title-memory по адресу |

*Спорные scoped (начать как core, выделить позже при доказанной выгоде):*
`fold.rs` (folded-форма, широкий охват wave64 CS + `fold_named` по имени),
`spill.rs` (`is_spilled` — structure builder), `emit/mesh_link.rs` (mesh+парный pixel),
`emit/lower/trips.rs` (constant-trip exemption — любой цикл; гейт дорогой),
`emit/lower/amd.rs` (host-гейт RDNA4, уже ключуется `host_settings`).

**CORE (остальные ~31) — глобальный ключ:**
`lib.rs, bvh.rs, dxbc.rs, dxil.rs, io.rs, ir.rs, native.rs, resource.rs, structure.rs,
spill.rs, fold.rs`, `gfx10/{fields,mod,opcodes,sp3}.rs`,
`emit/{mod,bitcode,container,cost,descriptor_data,lower,lds,sampler,shader,threading,wave,
mesh_link}.rs`, `emit/bitcode/{opt,census}.rs`, `emit/lower/{analysis,amd,trips}.rs`.

> Тест полноты (§3.5) обяжет: каждый файл ровно в одном классе; новые моду вне `by_hash/*`
> обязан быть зарегистрирован (правило `larp-main/AGENTS.md` §1, адаптировать в наш).

### 3.2. Реестр в `victory-shader/src/lib.rs` (сейчас 40 строк)

Добавить по образцу larp `lib.rs:47–136`:
- `SCOPED_*` константы `include_str!` для 9 scoped-файлов.
- `pub fn sources() -> &'static [&'static str]` — core `include_str!`.
- `pub fn scoped_sources()`, `pub fn aux_sources()`.
- **SWITCHES не трогаем** — наш механизм (`VICTORY_SHADER_SWITCHES` + `KEYED[54]` + тест
  полноты) богаче larp'овских 4. Оставить как есть.

### 3.3. Вынос per-program таблиц в данные (ключевая работа)

Чтобы правка одного правила давала PARTIAL, а не FULL, per-program таблицы нужно **вынести
из core-файлов в данные** (как larp `emit/by_hash/*.rs`), исключённые из `sources()`:
- новый каталог `emit/by_hash/` с файлами-данными: `wide_groups.rs`
  (`GROUPS_OF_64/128/512` из `mod.rs:1443–1498`), `write_only.rs` (`mod.rs:760–770`),
  `face_programs.rs` (`analysis.rs:259–267`), `wide_skip.rs` (`:329–336`),
  `last_resort.rs` (`:362`), `unfolded.rs` (`mod.rs:1554`), `water_tile.rs`
  (`water_tile_append.rs:8–12`).
- каждый начинается с маркера `// The entries of ...` (как larp `DATA_ENTRIES`,
  `tests/sources.rs:14`) — тест полноты распознаёт данные и не требует их в core.
- `mod.rs`/`analysis.rs` читают таблицы через `include!`/`use`, **логика не меняется**.
- Это механический рефакторинг (~200 строк переноса), но **без него B1 не даёт PARTIAL
  для per-program правок** — только для scoped/aux.

### 3.4. Аналог `rules_for` + изменения build.rs / shader_cache.rs / lockfile.rs

**Новый `emit/by_hash.rs` (или `emit/rules.rs`), `pub fn rules_for(container) -> [u8;32]`:**
- BLAKE3 контейнера → 16-hex (как `with_program`, `shader_cache.rs:240`) и `u64`.
- `native_programs` → stage/threads/wave64 (для гейтов own_bits/pair).
- `gfx10::decode`/скан фич → BVH/permute/backward-branch/cube/minmax/round16/buffer-store/
  memory (для scoped-гейтов).
- Feed (аналог `by_hash.rs:700–748`): теги для matched per-program таблиц + scoped-дайджесты
  (`blake3(SCOPED_*)`, `OnceLock`, как `scoped_digest` `:446`) **под теми же гейтами**, что
  использует `translate`. Ничего не применимо → `NO_RULES = [0;32]`.
- **Инвариант:** гейт в `rules_for` обязан совпадать с гейтом в `translate` (иначе stale).
  Тест `core_reaches_scoped_only_at_known_sites` (аналог larp `tests/sources.rs:139`) это
  фиксирует.

**`victory-gpu/src/shader_cache.rs`:**
- `cached()` (`:277`): `input = [build(32), rules(32), container]`; `KEYED = 64`;
  `Translate::convert` режет `&input[64..]` (`:270`).
- `host_shader` (`:238`): передаёт `rules_for(container)` в `cached`.
- `build()` (`:147`): остаётся глобальным (core + settings), **per-program таблицы больше
  не в core** → их правки не меняют `build()`.
- `translator_stamp()` (`:28`): **сохранить папку-штамп** (наше преимущество перед larp).

**Два варианта сборочного指纹а (выбрать один):**
- **(A, рекомендуется, ближе к larp) Runtime source-hash:** `build.rs` больше не обходит
  `src/`; хэширует только `Cargo.lock`-срез + `rust-toolchain.toml` + `Cargo.toml` →
  `VICTORY_TRANSLATOR_DEPS`. Runtime `shader_cache::build()` хэширует `sources()`
  (`include_str!`) + `shader_cache.rs` + DEPS + settings. `translator_stamp()` = runtime
  дайджест `sources()`+`shader_cache.rs`+DEPS (без settings, чтобы папка не зависела от
  switch'ей). Плюс: нет дублирования списков, тесты/aux исключены автоматически. Минус:
  рефактор штампа с build-time на runtime (~60 строк).
- **(B, консервативнее) Build-time core-only:** `build.rs` хэширует только core-файлы.
  Чтобы знать список без компиляции крейта — общий манифест `sources_manifest.rs`
  (`include!` в build.rs и в lib.rs), `CORE_FILES: &[&str]`. Минус: два списка (пути и
  `include_str!`) надо синхронизировать; тест полноты это ловит. Плюс: штамп остаётся
  build-time, меньше изменений.
- **`victory-shader/build.rs`** (`VICTORY_SHADER_SOURCE_HASH`): ребазировать на core-список
  (вариант A — убрать обход, оставить только скан switch'ей; вариант B — core-only).
  `translation_fingerprint()` (`mod.rs:537`) сейчас кэшем не используется — можно оставить
  или ребазировать согласованно.
- **`lockfile.rs` не меняется** — срез зависимостей уже корректен (`built_from`, `:54–79`).

### 3.5. Тесты (обязательные)

1. **Полнота покрытия** — интеграционный `victory-shader/tests/sources.rs` (аналог larp
   `tests/sources.rs:69`): каждый `.rs` в `src/` ровно в одном из {core, scoped, aux};
   данные `by_hash/*` — ни в одном; `#[cfg(test)]`-модули не в core/scoped. **В `tests/`,
   не в `src/`** — иначе правка теста сама меняла бы ключ (до B1 это FULL!).
2. **Scoped invalidation preserves unaffected** — аналог `shader_cache.rs:472–541`:
   N bucket'ов, флип дайджеста одного → ровно 1 miss, остальные warm; aux-only → 0 miss.
3. **`core_reaches_scoped_only_at_known_sites`** — аналог larp `tests/sources.rs:139`:
   core ссылается на scoped только в разрешённых местах; список гейтов `rules_for` ==
   список гейтов `translate`.
4. **Коллизии слотов** — `victory-shader/tests/slots.rs` (см. §4, C1).
5. Существующий `every_switch_of_the_translator_is_in_the_key` (`shader_cache.rs:657`)
   сохранить.

### 3.6. Флаг / штамп / сохранение старого кэша

- **Флаг не нужен** (как у larp). Нужен **новый штамп** + **сохранить старую папку**
  `t-a42ba4728dacddc4` до подтверждения стабильности нового кэша.
- GUI: показать штамп и класс инвалидации (FULL одноразово / дальше PARTIAL).
- Откат: вернуть старый сборщик → старая папка читается как прежде.
- **Не сломать пул N24** в `build.rs:95–145` (вариант A меняет только `main()` до
  `precompile()`; сам пул, `parallel_jobs`, `largest_first`, `pool_tests` не трогать).

### 3.7. Объём и риски stale-трансляций

- **Объём:** lib.rs реестр ~120; `emit/by_hash.rs` (rules_for+Feed+гейты) ~300–400;
  вынос данных ~200 (перенос); shader_cache ~80; build.rs ~40; victory-shader/build.rs ~20;
  тесты ~340. Итого **~900–1200** новых/изменённых + механический рефакторинг.
- **Риск stale:** новый модуль не зарегистрирован → молча переиспользуется старая
  трансляция. Митигация: тест полноты + правило регистрации (AGENTS) + тест гейтов.
- **Риск рассинхрона гейтов:** `rules_for` гейт ≠ `translate` гейт → stale. Митигация:
  тест `core_reaches_scoped_only_at_known_sites` + общий источник гейтов.
- **Риск aux-мисклассификации:** файл, реально влияющий на translate, помечен aux → stale.
  Митигация: консервативно `census.rs`/`fold.rs`/`spill.rs`/`trips.rs` оставить core на
  первом шаге; `rect.rs` aux безопасен (байты в pipeline-library name, §2.2).

---

## 4. C1 — таблица коллизий, сверенная с ТЕКУЩИМ диском + свободные номера

### 4.1. Наши занятые слоты (grep `pub const (SLOT_|USER_)`, `emit/shader.rs`)

**Корневые SRV (`t<n>` в `ROOT_CBV_SPACE=1`):**
| Символ | Номер | Строка |
|---|---|---|
| `SLOT_CODE_TABLE` | t249 | `shader.rs:46` |
| `SLOT_VIEW_ADDRESSES` | t250 | `:35` |
| `SLOT_TABLE_STRIDES` | t252 | `:31` |
| `SLOT_MEMORY` | t254 | `:76` |
| `SLOT_STRIDES` | t255 | `:26` |

**Корневые UAV (`u<n>`):**
| Символ | Номер | Строка |
|---|---|---|
| `SLOT_WAVE_SCRATCH` | u249 | `:107` |
| `SLOT_PAIR_MISSES` | u250 | `:98` |
| `SLOT_SAMPLED` | u251 | `:84` |
| `SLOT_MEET` | u252 | `:90` |
| `SLOT_FAULTS` | u253 | `:78` |

> Один номер в t- и u-пространстве — **разные** регистры (t252 TABLE_STRIDES vs u252 MEET;
> t250 VIEW_ADDRESSES vs u250 PAIR_MISSES; t249 CODE_TABLE vs u249 WAVE_SCRATCH). Это **не**
> коллизии. Коллизия — только внутри одного класса (t/t или u/u).

**USER-коды (`RootType::Other`):**
| Символ | Код | Строка | Примечание |
|---|---|---|---|
| `USER_MEMORY_BASE` | 0x100 | `:134` | |
| `USER_VIEW_ADDRESS` | 0x101 | `:140` | **+1 = 0x102 занят** (`descriptor_data.rs:90`, hi-половина адреса) |
| `USER_VIEW_BIAS` | 0x103 | `:148` | |
| `USER_ROOT_ADDRESS` | 0x104 | `:156` | **+1 = 0x105 занят** (`lower.rs:3847`, hi-половина) |
| `USER_DISPATCH_THREADS_X` | 0x106 | `:162` | |
| `USER_PIXEL_MASK` | 0x108 | `:169` | |
| `USER_GROUPS_X` | 0x109 | `:172` | |
| `USER_GROUPS_Y` | 0x10a | `:175` | |

### 4.2. Сверка таблицы аудита C1 с диском — ИСПРАВЛЕНИЯ

| Пункт аудита | Что на диске | Вердикт |
|---|---|---|
| `SLOT_SHIFTS=253` «ПРОВЕРИТЬ класс» | larp `shader.rs:65` — **t253** (SRV). Наш u253=FAULTS — **UAV**. **t253 свободен** | **Коллизии НЕТ** (разные классы). Аудит перестраховался |
| `SLOT_TABLES=252` коллизия | larp `shader.rs:97` — **t252**. Наш t252=TABLE_STRIDES | **Коллизия подтверждена** (t/t). Маппить на **t247** |
| `SLOT_RT_COUNTS=252` коллизия | larp `sites.rs:330` — **u252**. Наш u252=MEET | **Коллизия подтверждена** (u/u). Маппить на **u247/u246** |
| `SLOT_RTAS=248` «СВОБОДЕН, брать как есть» | larp `sites.rs:325` + `RTAS_VIEWS=4` (`:319`) → **t248..t251**. Наши t249/t250 **заняты** | **ОШИБКА аудита:** диапазон collides. Маппить на **t245..t248** (4 подряд свободных) |
| `USER_RTAS=0x105` «СВОБОДЕН» | larp `sites.rs:351` + `USER_RTAS+k`, k=0..3 → **0x105..0x108**. Наши 0x105 (implicit hi), 0x106, 0x108 **заняты** | **ОШИБКА аудита:** 0x105 не свободен. Маппить на **0x10b..0x10e** |
| `USER_GROUP_BASE=0x104` семант. коллизия | наш 0x104=ROOT_ADDRESS | Подтверждена. Маппить на **0x10f** (0x10b–0x10e отдали RTAS) |
| `USER_QUAD_MASK=0x109` коллизия | наш 0x109=GROUPS_X | Подтверждена. Маппить на **0x107** |
| `USER_ZERO=0x10a` коллизия | наш 0x10a=GROUPS_Y | Подтверждена. Маппить на **0x10f** (если GROUP_BASE на 0x107 — перераспределить) |
| «свободны 0x102, 0x107, 0x10b–0x10f» | **0x102 ЗАНЯТ** (VIEW_ADDRESS+1), **0x105 ЗАНЯТ** (ROOT_ADDRESS+1) | **ОШИБКА аудита.** Реально свободны: **0x107, 0x10b, 0x10c, 0x10d, 0x10e, 0x10f** |
| «ложная тревога 0x101..=0x10F» | `lower.rs`, `wave.rs`, `sp3.rs:667`, `crosslane_tests.rs:244` — операнды `v_permlane`/`row_shl` | Верно, **не** USER-регистры |

### 4.3. Итоговые свободные номера (на текущем диске)

- **Слоты, свободные в ОБОИХ классах (t и u):** **246, 247, 248** (и всё ниже 249).
  Дополнительно: t251, t253 свободны; u254, u255 свободны.
- **USER-коды свободные:** **0x107, 0x10b, 0x10c, 0x10d, 0x10e, 0x10f**.
  **0x102 и 0x105 — НЕ свободны** (implicit hi-половины парных адресов).

### 4.4. Дизайн C1 (брать идею, не код)

- Интеграционный тест `victory-shader/tests/slots.rs` (~120–150 строк): перечислить все
  `SLOT_*`/`USER_*` (через `pub use` из `emit`),.assert pairwise disjoint **внутри класса**
  (t/t, u/u), учесть implicit `+1` диапазоны (`USER_VIEW_ADDRESS+1`, `USER_ROOT_ADDRESS+1`,
  будущие `USER_RTAS+k`), assert что новые larp-маппинги не пересекаются с нашими.
- **`src/` не трогает** → даже до B1 **не инвалидирует кэш** (интеграционный тест вне `src/`).
- Реестр слотов (константы) уже есть в `shader.rs`; C1 добавляет **инвентаризацию + тест**,
  а не новый код. Вердикт: **БРАТЬ**, дёшево, NONE-цена.

---

## 5. N25 / N26 / B12 — feasibility + дизайн + зависимости

### 5.1. N25 — loop report

**Что у нас УЖЕ есть (лучше larp):**
- `emit/lower.rs:657` `LOOP_LIMIT = 1<<20`; `:15023–15045` `loop_cap`:
  per-stage **128 pixel / 256 vertex+mesh / 4096 compute** (`:15040–15042`) — **те же**
  дефолты, что у larp (`lower.rs:15100–15102`).
- **Плюс trips-exemption**, которого у larp НЕТ: `:15038` `own = self.trips.get(&h)`,
  `own.max(1<<7/8/12)` — цикл с известным constant trip-count освобождается от cap
  (`lower/trips.rs:44` `constant_trip`, `TRIP_CEILING=1<<16` `:13`). larp просто режет
  все циклы stage-лимитом. **Наш подход объективно лучше.**
- `VICTORY_SHADER_LOOP_LIMIT` уже ключуется: `build()` хэширует `loop_limit()`
  (`shader_cache.rs:153–161`), switch в `ELSEWHERE` (`:659`).

**Чего НЕТ (это и есть N25):** runtime **report-буфер** — запись «хэш программы +
console-offset заголовка цикла», когда лимит остановил lane. У larp:
`larp-gpu/src/loopreport.rs` (113 строк) + `emit/shader.rs:127–148`
(`LOOP_REPORT_ENTRIES=1<<16`, `loop_report_slot`, `loop_report_entry`) + `emit/mod.rs:170`
`loop_report()` (diagnostics + `LARP_LOOP_REPORT`).

**Дизайн (кратко):**
- Новый `victory-gpu/src/loopreport.rs` (~110 строк, порт `loopreport.rs`): CPU-mapped
  буфер 4 dword/запись, `show()` в view-heap слот, `report()` читает+очищает, лог при
  первом обнаружении, torn-entry маркер.
- `emit`: `loop_report_entry/read/slot` (~60 строк) + эмиссия store в `abort_block`
  (`lower.rs:15076`) при diagnostics+switch (~40 строк).
- **`VICTORY_LOOP_REPORT` добавить в `KEYED`** (54→55) — report меняет трансляцию (stores).
  `VICTORY_SHADER_LOOP_LIMIT` уже в `ELSEWHERE`. Тест полноты switch'ей поймает.
- View-heap слот: у larp `heap_view_slot+1` (динамический слот хипа, **не** корневой
  параметр) → наш `descriptor/host.rs` должен выделить слот; **новых корневых SLOT_ не
  нужно** (план `:503` подтверждает).

**Зависимость:** B1 (чтобы новый switch/модуль не стоил FULL) **или** явное добавление в
`KEYED` (тогда PARTIAL по switch-ключу, но модуль `loopreport` в core → правки core = FULL).
**Вердикт: БРАТЬ частично** (только report; лимиты уже наши). Объём ~250–350. Цена PARTIAL.

### 5.2. N26 — mesh edge flags

**У нас УЖЕ реализовано ЛУЧШЕ:**
- `emit/lower.rs:14704–14755` `emit_indices`: маска **`0x1FF`** (9 бит индекса) на каждый
  corner (`:14736` `(shift, mask) = (10*k, 0x1FF)`), edge flag (биты 9/19/29) **безусловно**
  отбрасывается. Комментарий `:14699–14703` прямо описывает 9-бит индекс + edge flag.
- Тесты: `emit/mod.rs:3751` `primitive_export_indices_drop_the_edge_flags`, `:3776`
  `edge_flagged_triangles_draw_as_unflagged_ones` (рисует с флагами и без).
- larp (`emit/mod.rs:926–933` `corner_index_mask`): **по умолчанию `0x3FF`** (10 бит,
  индекс+флаг слитно → flagged corner ≥512 уходит за vertices и cull'ится), и только
  `LARP_MESH_EDGE_FLAGS=1` даёт `0x1FF`. **Наш безусловный `0x1FF` корректнее их дефолта.**

**План N26 целился в `mesh_link.rs` — это ОШИБКА:** `mesh_link.rs` (141 строка) занимается
линковкой сигнатур mesh↔pixel, **не** чтением corner. Чтение corner — в `lower.rs:emit_indices`.

**Вердикт: НЕ БРАТЬ.** Уже сделано лучше, switch не нужен, в ключе нечего добавлять.
Объём 0, цена NONE. Закрыть N26 как «уже реализовано (лучше larp)».

### 5.3. B12 — Blackwell shadow policy

**Механизм larp (`shader_replace.rs:928–973`):** `nvidia_shadow_policy(hash, stage,
env_override, driver_version, is_blackwell, has_od)`: только `compute` +
`191ecaed66eea3b1` (`CS_ShadowRenderTiledCascades`); Blackwell && driver `61600..62100` →
`-Od` sidecar (или `SkipMissingOd`); Ada/Ampere/Turing → `-O3`; override `1|o3|on/od/0|off|skip`.
Хост-факты: `host.rs:17744` `is_nvidia_blackwell` (по DXGI Description, `:18920`
`is_nvidia_blackwell_description`), `:17779` `nvidia_driver_version` (UMD →
`:17771` `(build%10)*10000+revision`).

**Что у нас есть:**
- `host.rs:1527–1531` `driver()` — **тот же** `CheckInterfaceSupport(&IDXGIDevice::IID)`
  UMD-запрос (i64). Порт `nvidia_driver_version_from_umd` тривиален (~10 строк).
- `host.rs:1438` `set_host_nvidia(vendor==0x10DE)` — vendor уже есть; Blackwell-детекта нет
  (добавить ~30 строк по DXGI Description).
- **Per-hash механизм:** `emit/mod.rs:440` `with_shader_opt(passes, f)` — scoped override
  оптимизационных проходов (сейчас используется в тестах `opt.rs`). `shader_opt()` (`:423`)
  читает `VICTORY_SHADER_OPT` глобально. **Можно выбрать `-Od`-эквивалент per-hash без
  внешнего HLSL:** для matched программы на Blackwell+driver обернуть трансляцию в
  `with_shader_opt(0)` (или урезанный набор проходов) → менее оптимизированный DXIL →
  `ptxas` не OOM.
- Хэша `191ecaed66eea3b1` в нашем дереве **нет** (grep по `crates/` — 0 совпадений; только
  в docs). Но это BLAKE3-16hex контейнера того же тайтла — программа у нас транслируется
  (просто не named). `with_program` использует тот же формат хэша.

**Дизайн (кратко, нашим per-hash, не replacement-папкой):**
- В `emit`: per-hash политика `shadow_od_policy(hash, stage, host_facts) -> bool` (~40 строк),
  matched → `with_shader_opt(0)` вокруг `translate` этой программы.
- Хост-факты (blackwell + driver) пробросить в транслятор (аналог `set_host_nvidia`,
  ~30 строк) **и включить в per-program `rules_for`** (B1), чтобы ключ записи зависел от
  драйвера **только для этой программы**.
- Флаг `VICTORY_NVIDIA_SHADOW_REPLACE=auto|o3|od|0` + GUI; в `KEYED`/`ELSEWHERE`.
- **Без B1:** driver-факт пришлось бы класть в глобальный `build()` → **FULL на каждую
  смену драйвера** (неприемлемо). **С B1:** PARTIAL (один шейдер). → **зависимость B1.**

**Честный риск:** OOM у larp возникал при компиляции **replacement-HLSL с `-O3`**, а не
обязательно нашего вывода транслятора. Применимость к нашему 5090 (драйверы 581.80/617.42,
617.42 ∈ 61600..62100) **надо подтвердить замером** на нашем DXIL для этой программы.
Механизм переносим, эффект — под проверку.

**Вердикт: БРАТЬ идею per-hash**, зависимость **B1**, объём ~120–200, цена PARTIAL.
Не брать replacement-папку (C7 SKIP — наш per-hash уже даёт эквивалент без внешнего HLSL).

---

## 6. Риски + обязательные тесты

| Риск | Митигация | Тест |
|---|---|---|
| **Stale-трансляции:** новый модуль не зарегистрирован в `sources()` | правило регистрации (AGENTS) + тест полноты | `tests/sources.rs` coverage (каждый файл ровно в 1 классе) |
| **Рассинхрон гейтов** `rules_for` vs `translate` | общий источник гейтов + аудит ссылок | `core_reaches_scoped_only_at_known_sites` |
| **Aux-мисклассификация** (влияющий файл помечен aux) | консервативно core для спорных (`census/fold/spill/trips`); `rect.rs` проверен (байты в library name) | coverage + ручной аудит |
| **Одноразовая FULL-инвалидация** 25 789 | сохранить старую папку `t-a42ba4728dacddc4`; откат сборщиком | — |
| **Сломать пул N24** при правке build.rs | менять только `main()` до `precompile()`; пул/тесты не трогать | `pool_tests` (`build.rs:191–229`) |
| **Коллизии слотов** при переносе larp-механизмов | маппинг на свободные (§4.3) + тест | `tests/slots.rs` |
| **B12 эффект не подтверждён** | замер на нашем DXIL до включения | A/B на 5090/617.42 |
| **N25 report меняет трансляцию** | switch в `KEYED` | `every_switch_of_the_translator_is_in_the_key` |

**Обязательный минимум тестов для B1:** (1) полнота покрытия, (2) scoped invalidation
preserves unaffected, (3) core→scoped только в известных местах, (4) коллизии слотов,
(5) сохранить тест полноты switch'ей. Все интеграционные — **в `tests/`, не в `src/`**.

---

## 7. Объём (строк) + пересечения по файлам

| Файл | B1 | C1 | N25 | N26 | B12 | Пересечения |
|---|---|---|---|---|---|---|
| `victory-shader/src/lib.rs` | ~120 (реестр) | — | — | 0 | — | **только B1** |
| `victory-shader/src/emit/by_hash.rs` (новый) | ~300–400 | — | — | 0 | ~40 (политика) | B1 + B12 |
| `victory-shader/src/emit/by_hash/*` (новый, данные) | ~200 (вынос) | — | — | 0 | — | **только B1** |
| `victory-shader/src/emit/mod.rs` | рефактор таблиц | — | ~60 (report) | 0 | ~30 (хост-факты) | B1/N25/B12 — сериализовать |
| `victory-shader/src/emit/lower.rs` | — | — | ~40 (store) | 0 | — | N25 |
| `victory-shader/src/emit/shader.rs` | — | (константы есть) | ~60 (entry/slot) | 0 | — | N25 |
| `victory-gpu/build.rs` | ~40 (core-only/runtime) | — | — | 0 | — | **делит с N24 (уже внедрён) — не сломать пул** |
| `victory-gpu/src/shader_cache.rs` | ~80 (KEYED=64, rules) | — | +1 KEYED | 0 | KEYED | **только этот трек** (B1/N25/B12) |
| `victory-gpu/lockfile.rs` | 0 (не меняется) | — | — | 0 | — | **только этот трек** |
| `victory-gpu/src/loopreport.rs` (новый) | — | — | ~110 | 0 | — | N25 |
| `victory-gpu/src/host.rs` | — | — | — | 0 | ~40 (blackwell/driver) | B12 |
| `victory-shader/tests/sources.rs` (новый) | ~150 | — | — | 0 | — | B1 |
| `victory-shader/tests/slots.rs` (новый) | — | ~120–150 | — | 0 | — | C1 |
| `victory-shader/build.rs` | ~20 (ребазир) | — | — | 0 | — | B1 |

**Итого B1:** ~900–1200 новых/изменённых + механический вынос таблиц.
**C1:** ~120–150 (тест). **N25:** ~250–350. **N26:** 0. **B12:** ~120–200.

**Ключевые пересечения:**
- `build.rs` делит B1 с **N24 (уже внедрён)** — править только指纹-часть `main()`,
  пул `precompile/parallel_jobs/largest_first/pool_tests` (`:95–229`) **не трогать**.
- `shader_cache.rs` / `lockfile.rs` — **только этот трек** (B1/N25/B12), не делит с планом N.
- `victory-shader/src/lib.rs` — **только B1**.
- `emit/mod.rs` делит B1/N25/B12 → **сериализовать** внутри трека.
- C1 и тесты B1 — интеграционные (`tests/`), `src/` не трогают → **NONE-цена**, можно
  делать даже до B1 (но логичнее вместе).

**Порядок:** B1 первой (снимает блокер Волны C) → C1 (тест, дёшево) → N25 (report) →
B12 (per-hash, после замера). **N26 закрыть как «уже реализовано лучше».**
