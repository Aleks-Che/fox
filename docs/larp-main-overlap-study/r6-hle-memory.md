# R6 — HLE waits / память: A12 wait-spin, B9 memory-orphans

- **Дата:** 2026-12-09. Изучал координатор в основной сессии (субагент упал в квоту провайдера).
- **База:** наша `windows10` HEAD `20f98d4`, `larp-main/` read-only.

## 1. Резюме вердиктов

| Фича | Вердикт | Брать? | Флаг / дефолт |
|---|---|---|---|
| A12 `LARP_WAIT_SPIN_US` | **COMPLEMENTARY (новая поверхность, не пересечение)** | **ДА, opt-in OFF** | `VICTORY_WAIT_SPIN_US=<0..200>`, дефолт 0 = хуки НЕ ставятся |
| B9 `LARP_MEMORY_ORPHANS` | **OURS-BETTER** | **SKIP** | — (наш `let_go_idle` ON по умолчанию и богаче) |

## 2. A12 — wait spin

### Механизм larp (`crates/larp-hle/src/modules/waits.rs`, 359 строк, прочитан целиком)
- Хукает **импорты тайтла** `WaitForSingleObject`/`WaitForSingleObjectEx` из `kernel32.dll`, `kernelbase.dll`, `api-ms-win-core-synch-*` (:177).
- **Хуки ставятся ТОЛЬКО при `wait_spin_us() != 0`** (:170-173) — дефолтный путь не добавляет ни ветки, ни atomic-read на wait.
- `wait_with_spin` (:98-131): non-alertable single-object wait с ненулевым таймаутом кратко поллится `wait(0)` с шагом `spin_loop` 1 µs до дедлайна `spin_us`; **только `WAIT_TIMEOUT` ретраится**; сигнальный результат poll'а возвращается сразу (auto-reset потребляется ровно один раз); финальный блокирующий wait сохраняет **оригинальный таймаут** caller'а; zero-timeout НЕ спиннится (это не peek — acquisition принадлежит caller'у).
- `wait_ex_with_spin` (:136-147): **alertable wait'ы обходят спин полностью** (APC delivery — ответственность host API).
- `parse_wait_spin_us` (:50-54): clamp `MAX_WAIT_SPIN_US=200`, невалидное → 0; предупреждение при запросе >200 (:67-72). Фиксируется при инициализации модуля до резолва импортов (:57-86).
- Отдельный `Sleep`-хук (:24-40) кормит `framewaits::title_sleep` (диагностика мест сна тайтла) — **у нас framewaits нет**, этот срез не переносим без новой подсистемы.
- Тесты (:182-358): 10 штук, включая живые event/mutex (auto-reset однократное потребление, abandoned mutex ownership, сигнал после спин-окна виден финальным wait'ом).
- Док larp: «see the FAQ before enabling», длинный спин «can steal time from workers» — на 8C/16T 7800X3D это реальный риск (16 потоков victory-list).

### Наша реализация
- **0 хуков waits тайтла.** Все хиты `WaitForSingleObject`/`Sleep` в `crates/victory-hle/src` — внутренние host-использования: `host.rs:169,244` (join потока), `lifecycle.rs:691-703` (ожидание завершения), `dstorage.rs:3694-3811` (тесты/поллинг события), `audio/capture.rs:28,190` (поллинг процесса захвата). Ни одного `hle_export!(WaitFor…/Sleep)`.
- Наш `VICTORY_WAIT_SPIN` (`shadow.rs:2217-2232`, clamp 2000 µs) — **другое**: спин GPU-распределения работы, не спин title-ожиданий. Пересечения нет.
- Следовательно A12 — не «улучшение нашего пути», а **новая HLE-поверхность**. План (§0.2) исключил её как «требует новых хуков, меняет семантику синхронизации → отдельная задача с риском». Дизайн larp этот риск закрывает: opt-in, хуки только при включении, alertable/zero-timeout обходятся, только WAIT_TIMEOUT ретраится, оригинальный таймаут сохраняется.

### Вердикт и дизайн
**COMPLEMENTARY, брать как opt-in OFF** (польза без рига не доказана; larp сам держит OFF и предупреждает FAQ).
1. Новый `crates/victory-hle/src/modules/waits.rs`: перенос `wait_with_spin`/`wait_ex_with_spin`/`parse_wait_spin_us`/`wait_spin_us` **дословно по семантике** (имя `VICTORY_WAIT_SPIN_US`, clamp 200).
2. Регистрация модуля: exports `WaitForSingleObject`/`WaitForSingleObjectEx` добавляются **только при `wait_spin_us() != 0`** (как у larp :170-173) — дефолт нулевой оверхед. DLL-маски те же.
3. **НЕ переносить** `Sleep`-хук / framewaits (нет нашей подсистемы-потребителя; pass-through Sleep ничего не даёт).
4. Тесты: перенос всех 10 larp-тестов (они без GPU, на живых event/mutex) + тест «при 0 хуки не зарегистрированы».
5. GUI-поле (финальный проход лаунчера): слайдер 0..200, предупреждение «может воровать CPU у workers; включать только после A/B на 7800X3D».
- **Риски:** средние (семантика синхронизации тайтла). Митигация: дословный перенос проверенного дизайна larp + тесты + OFF-дефолт + cap 200. Включение — только после рига.
- **Объём:** ~120 строк + ~180 строк тестов.
- **Файлы:** новый `waits.rs` + регистрация в модульном реестре victory-hle. Не пересекается ни с кем (kernel.rs не трогается).

## 3. B9 — memory orphans (locate-шаг выполнен)

### Механизм larp (`crates/larp-gpu/src/memory.rs:128-199`)
- `IDLE_FRAMES=8`; `orphaned(holders, used, now) = holders == 1 && used + 8 <= now` (:152-154): host-копию держит **только адресная таблица** memory-reading шейдеров (`Arc::strong_count == 1`) и никто не называл её 8 кадров.
- `orphans_let_go()` (:160-163): `LARP_MEMORY_ORPHANS=1`, **OFF** по умолчанию; комментарий: «A shader that reaches such a copy's pages after it is let go reads zeros for a frame … which no run in the world has been checked for yet (#468)».
- `LetGo(Vec<Arc<Shadow>>)` с `Drop → host::retire` (:168-176), объявлен до guard'а таблицы.
- Страницы обнуляются как при любом возврате номера; дотянувшийся шейдер отметит fault и получит актуальную копию.

### Наша реализация — locate (все хиты IDLE_FRAMES/orphaned/let_go_idle)
- **`shadow.rs:4702-4741` `let_go_idle()`** — прямой аналог и **надмножество** larp-орфанов:
  - `Arc::strong_count(s) == 1` (:4719) — тот же holders==1 (копию держит только таблица `LOOSE` окон title-памяти);
  - `long_ago(used, idle_ms, IDLE_FRAMES=4)` (:4720) — idle-кадры **плюс idle_ms** (у larp только кадры); `idle_ms` RAM-aware (`ram_idle_ms(available_physical_ram())`, :4712-4715);
  - **`references(&s.buffer) == 1` (:4721)** — дополнительный guard: ни один дескрипторный слот не вьюит буфер (у larp этого нет);
  - комментарий (:4692-4697): «only the table of windows holds its copy: no list not yet reset reads or writes it, no pass over the heap keeps its range, no submission is comparing it»;
  - `bump_buffer_view_epoch()` + trail-лог + счётчики `LET_GO[2]` + `host::retire(shadow)` (:4728-4740);
  - зовётся **до сабмита потоком сабмита** (:4701) — как у larp.
- **`resource.rs:3027-3160` `let_go_idle()`** — host-копии буферов/текстур: `VICTORY_TEXTURE_SWEEP` **ON** по умолчанию, VRAM-budget-aware sweep (`sweep_budget`), aside-воркер (`VICTORY_SLOT_EVICT_ASIDE`), replaced-копии, `IDLE_FRAMES=4` + `IDLE_MS`/`UNMAPPED_IDLE_MS`, guard «no descriptor slot views it» (:3002-3004).
- **`texture.rs:1021-1046` `let_go_idle()`** — staging-буферы (системная память), `IDLE_FRAMES=4` + idle_ms + «no list holds».
- `descriptor.rs:1768 forget_resource` — амортизированный 1/256 возврат слотов (другой срез, не орфаны).
- Совокупность `LOOSE` (окна) + `TEXTURES` (буферы/текстуры) + staging покрывает ту же популяцию host-копий, что единая таблица `Memory::copies` у larp.

### Вердикт
**OURS-BETTER → SKIP.** Наш механизм: ON по умолчанию (larp — OFF, experimental), idle-кадры **+ idle_ms + RAM-aware**, дополнительный guard по дескрипторным слотам, epoch-bump, три раздельных sweep'а по классам памяти. Перенос larp-орфанов добавил бы более слабый дубль. Подозрение аудита («вероятно эквивалент уже есть») **подтверждено с доказательством**.

## 4. Итог трека
- Брать: **A12 wait-spin** как opt-in OFF (новый модуль waits.rs, дословная семантика larp, 10 тестов).
- SKIP: **B9** (наш `let_go_idle` богаче и ON).
- Кэш шейдеров не трогается. Файлы disjoint со всеми треками.
