# План аккуратного внедрения пересекающихся фич larp-main (раунд 2)

- **Дата:** 2026-12-09. **База:** `windows10`, HEAD `20f98d4` (план N1–N26 выполнен, 14 коммитов).
- **Предшественники:** `docs/larp-main-audit-report.md` (аудит), `docs/larp-main-new-capabilities-plan.md` (раунд 1, выполнен), `docs/larp-main-plan-execution-status.md`.
- **Цель (пользователь):** внедрить фичи larp, которые пересекаются с нашими, аккуратно, не сломав наши. Приоритет larp — только где его реализация объективно лучше.
- **Изучение:** `docs/larp-main-overlap-study/r{1..6}-*.md` — 6 сравнительных отчётов (R2/R3/R6 выполнены координатором после квотных сбоев субагентов; R1/R4/R5 — субагентами).
- **Решение пользователя:** B1 принят (одноразовая смена штампа кэша 25 789, старая папка сохраняется).

## 1. Сводные вердикты

| Фича | Вердикт | Решение | Флаг / дефолт | Трек |
|---|---|---|---|---|
| A7 fast-heap-tables | EQUIVALENT/OURS-BETTER | SKIP | — | — |
| B4 pipeline-wait-budget | OURS-BETTER | SKIP | — | — |
| A5 dirty-reset slice | OURS-BETTER | SKIP (наш reset fast-path сильнее) | — | — |
| A5 пул State + батчинг IDLE | COMPLEMENTARY | **ВНЕДРЯТЬ** | `VICTORY_STATE_POOL=0` откат, ON | S1 |
| A8 skip-untouched-lists | COMPLEMENTARY | **ВНЕДРЯТЬ opt-in** | `VICTORY_SKIP_UNTOUCHED_LISTS=1`, OFF | S2 |
| A4 гигиена reaper (байт-бюджет/bounded/приоритет) | COMPLEMENTARY | **ВНЕДРЯТЬ** | `VICTORY_OPT_RELEASE_HELD=0` откат, ON | S3 |
| A4 try_lock+RECHECK non-behind | COMPLEMENTARY (опц.) | по результату S3 | тот же флаг | S3 |
| A9 copy-batch | OURS-BETTER | SKIP (SendPreludeBundle уже единый; sync_bake/upq инварианты) | — | — |
| A12 wait-spin | COMPLEMENTARY (новая поверхность) | **ВНЕДРЯТЬ opt-in** | `VICTORY_WAIT_SPIN_US=<0..200>`, 0 | S4 |
| B9 memory-orphans | OURS-BETTER | SKIP (наш let_go_idle ON и богаче) | — | — |
| A6.1 null_kind зеркало | **LARP-BETTER** | **ВНЕДРЯТЬ** (5 видов, skip+put, счётчик пропусков) | `VICTORY_OPT_VIEW_MIRROR=0` откат, ON | S6 |
| A6.2 shadow strides | OURS-BETTER | SKIP (наш CardTable.shadow уже пропускает no-op WC + dirty-RMW + prelude) | — | — |
| A6.3 is_buffer | OURS-BETTER | SKIP (наши buffers/changed lock-free Slots, локов нет) | — | — |
| B7 descriptor-stripes | **LARP-BETTER** | **ВНЕДРЯТЬ opt-in** (цель Made.locks, НЕ kept; choke-point Made::lock) | `VICTORY_DESCRIPTOR_STRIPES=0\|1\|2`, дефолт 0 | S6 |
| B1 scoped-ключи кэша | **LARP-BETTER** | **ВНЕДРЯТЬ** (принято пользователем) | без флага; новый штамп, старая папка сохраняется | S5 |
| C1 тест коллизий слотов | БРАТЬ (идея) | **ВНЕДРЯТЬ** (tests/, цена NONE) | — | S5 |
| N25 loop report | частично (лимиты уже наши лучше) | **ВНЕДРЯТЬ report-буфер** после B1 | `VICTORY_LOOP_REPORT=1` в KEYED | S5 |
| N26 mesh edge flags | OURS-BETTER (безусловный 0x1FF) | **ЗАКРЫТЬ** — уже реализовано лучше | — | — |
| B12 Blackwell shadow per-hash | БРАТЬ идею | **ВНЕДРЯТЬ** после B1; эффект под замер на риге | `VICTORY_NVIDIA_SHADOW_REPLACE=auto\|o3\|od\|0` | S5 |
| C2 HWRT/rayquery | отдельная веха | НЕ в этом раунде (после B1 + стабилизации) | — | — |
| B10 guard-hot | ДУБЛЬ | SKIP | — | — |

## 2. Треки и очерёдность (disjoint по файлам)

| Трек | Содержание | Файлы | Статус |
|---|---|---|---|
| **S1** | A5 пул State + батчинг IDLE | `list.rs`, `draw.rs` (только recycle_clear+тесты) | запущен (субагент) |
| **S4** | A12 wait-spin модуль | новый `victory-hle/src/modules/waits.rs` + реестр | запущен (субагент) |
| **S2** | A8 skip-untouched (opt-in OFF) | `host.rs` submit-цикл :9495-9524 + guard-метод | после S1 (draw.rs не делит, но host.rs сериализовать с S3) |
| **S3** | A4 гигиена reaper | `host.rs` bury :813-871, опц. `queue.rs` release_held | после S2 (один host.rs) |
| **S6** | A6.1 null_kind + B7 stripes | `descriptor/host.rs`, новый `descriptor/host/stripes.rs` | запущен (субагент) |
| **S5** | B1 → C1 → N25 → B12 (сериализовать внутри) | `victory-shader/src/lib.rs`, `emit/by_hash*`, `emit/mod.rs`, `victory-gpu/build.rs` (НЕ пул N24), `shader_cache.rs`, `loopreport.rs`, `tests/` | после S1–S4/S6 гейтов; B1 первой |
| **S7** | GUI-лаунчер: новые флаги одним коммитом | `apps/victory-launcher/src/{config,ui,runner}.rs` | финальный проход |

Правила: субагентам запрещены коммиты/fmt; координатор проверяет и коммитит по трекам. `victory-shader` не трогается до S5/B1. Кумулятивный `git diff e8b3b84 HEAD -- crates/victory-shader` пуст до B1.

## 3. Инварианты (проверять после каждого трека)
- clippy `--workspace --tests -D warnings` и `--all-features` → 0.
- Тесты: `--skip watch:: --skip shadow::` (предсуществующий hang машины); предсуществующий фейл `draw::shared_table_tests` (Basic Display Adapter) — не регрессия.
- Не трогать: MAX_VIEW_BUCKETS=4/SPREAD_CHUNK=64MiB/UNDER_THREADS=8; NARROW+BarScratch; ListViews/view_gen/SharedTables/raw_view_cached/kept_raw; CARD_COMPARE_BATCH+sync_bake(ahead::drain); Agility 620; встроенные таблицы/патчи; bury_lag (защита page-fault device-loss); пул N24 в build.rs.
- Отклонённые подходы не предлагать: SLOTS_BITMAP, ALIAS_TARGETS, PORT_CONSTANTS на NVIDIA, SEND_CHANGED, UPLOAD_QUEUE>0 на Win10.
- Слоты (C1, сверено с диском): свободны 246/247/248 (t и u), USER 0x107/0x10b–0x10f; **0x102 и 0x105 ЗАНЯТЫ** (hi-половины); RTAS-диапазон маппить t245–248, USER_RTAS 0x10b–0x10e.
- B1: сохранить папку-штамп (наше преимущество); старую `t-a42ba4728dacddc4` не удалять; тесты полноты покрытия + scoped invalidation + гейты rules_for==translate + коллизии слотов; KEYED 32→64 (build+rules).
- PowerShell 5.1 без &&; UTF-8 без BOM; бинарники не коммитить.

## 4. Журнал выполнения
(заполняется координатором по мере коммитов)

| Трек | Коммит | Гейты | Примечания |
|---|---|---|---|
| S1 | `2067829` | clippy 0; gpu 655/1 предсущ./37 ign (threads=1); shader пуст | пул State+батчинг IDLE, 6 тестов |
| S4 | `a3a646a` | clippy hle 0; hle 239✅; shader пуст | waits.rs 352 строки, 11 тестов, hooks только при spin!=0 |
| S6 | `a4302d0` | clippy 0; gpu 655/1; shader пуст | null_kind mirror + stripes, 10 тестов |
| S2 | `5a9eb56` | clippy 0; gpu 655/1; shader пуст | skip-untouched opt-in OFF, keep-last, 6 тестов |
| S3 | `2b97cb8` | clippy 0; gpu 665/1 предсущ./37 ign (threads=1); bury_lag/behind не тронуты | гигиена reaper: байт-бюджет 64MiB, bounded sync_channel(64), BELOW_NORMAL; try_lock пропущен (обосновано); 10 тестов |
| S5 | `1f9c3ce` | clippy workspace 0 + all-features 0; sources/slots 7/7; shader_cache 5/5; gpu 667/1 предсущ./37 ign | B1 scoped-ключи (штамп t-9286ea3351463352, старая папка сохранена, пул N24 цел, KEYED 55) + C1 тест слотов + N25 loop-report; 24 файла +1466/−182 |
| B12 | `b39e2c5` | clippy workspace all-features 0; sources/slots 7/7; shader_cache 6/6; gpu 670/1 предсущ. | Blackwell per-hash shadow policy (with_shader_opt(0), tag 20 rules_for PARTIAL, флаг auto); 4 файла +413/−11 |
| S7 | `19ee871` | clippy launcher 0; launcher 12✅; crates не тронуты | 8 полей + вкладка «Производительность (LARP)» + shadow policy в диагностике; окно 696→776 |

## 5. Финальный гейт раунда 2 (после B12, HEAD b39e2c5)
- `cargo clippy --workspace --all-features --tests -- -D warnings` → **0**.
- `cargo test --workspace --no-fail-fast -- --test-threads=1 --skip watch:: --skip shadow::` → **2 targets failed: gpu + shader, оба средовые предсуществующие** (gpu 670/1 `draw::shared_table_tests` Basic Display Adapter; shader 488/62 «no SM 6.6 device»). Все остальные крейты зелёные: core/formats/game/hle(239)/loader/pe/pipeline/tracy(9)/xtask(9)/launcher(12)/victory app; victory-shader tests/sources(4)+slots(3) ✅.
- Кэш шейдеров: новый штамп `t-9286ea3351463352` (B1, одноразово, принято пользователем); старая папка `t-a42ba4728dacddc4` сохранена на диске для отката. Пул N24, папка-штамп, switch-механизм (KEYED 55 + ELSEWHERE) целы.
- **8 коммитов поверх `20f98d4`:** a3a646a(S4) 2067829(S1) 5a9eb56(S2) a4302d0(S6) 2b97cb8(S3) 1f9c3ce(S5) 19ee871(S7) b39e2c5(B12).
- Отложено до рига (нет GPU): живые A/B всех opt-in (skip-untouched, wait-spin, stripes mode 1/2), эффект B12 на 5090/617.42, визуальная проверка N25 loop-report, холодный прогрев нового штампа.
- SKIP (наше лучше/эквивалентно, доказано в отчётах): A7, B4, A5-dirty, A6.2, A6.3, A9, B9, N26, B10, C2 (отдельная веха).
| R1 | отчёт готов | — | A6.1+B7 LARP-BETTER; A6.2/A6.3 OURS-BETTER |
