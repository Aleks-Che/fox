@echo off
setlocal EnableExtensions DisableDelayedExpansion
if not "%~1"=="" if /i not "%~1"=="pareto-residency" (
  echo Usage: Play-VIctory.cmd pareto-residency 1>&2
  exit /b 2
)
if not defined VICTORY_GAME_DIR (
  echo Set VICTORY_GAME_DIR to the folder containing your title executable. 1>&2
  exit /b 2
)
if not exist "%VICTORY_GAME_DIR%\game_scarlett_master.exe" (
  echo game_scarlett_master.exe not found in VICTORY_GAME_DIR: "%VICTORY_GAME_DIR%" 1>&2
  exit /b 2
)
set "runner=%~dp0victory-3d-rtx-pareto-residency.exe"
if not exist "%runner%" set "runner=%~dp0target\release\victory.exe"
if not exist "%runner%" (
  echo Extract the Windows release or run cargo build --release --locked -p victory. 1>&2
  exit /b 2
)
for %%I in ("%runner%") do set "runner_dir=%%~dpI"
if not exist "%runner_dir%D3D12\D3D12Core.dll" (
  echo Warning: "%runner_dir%D3D12\D3D12Core.dll" not found. 1>&2
  echo Run "cargo xtask agility" to install the DirectX 12 Agility SDK ^(required on Windows 10^). 1>&2
)
if not defined VICTORY_AMBIENT_AIR set "VICTORY_AMBIENT_AIR=1.5"
if not defined VICTORY_AMBIENT_MARCH set "VICTORY_AMBIENT_MARCH=1.5"
if not defined VICTORY_CACHE_DIR set "VICTORY_CACHE_DIR=%LOCALAPPDATA%\VIctory\cache-pareto"
if not defined VICTORY_TEXTURE_NO_WAIT set "VICTORY_TEXTURE_NO_WAIT=1"
if not defined VICTORY_RELAY set "VICTORY_RELAY=2"
if not defined VICTORY_WIDE_BACK set "VICTORY_WIDE_BACK=1"
if not defined VICTORY_CARD_REHASH_RUNS set "VICTORY_CARD_REHASH_RUNS=1"
if not defined VICTORY_JOIN_COPIES set "VICTORY_JOIN_COPIES=1"
if not defined VICTORY_INDIRECT_WINDOW set "VICTORY_INDIRECT_WINDOW=1"
if not defined VICTORY_RELAY_COPY set "VICTORY_RELAY_COPY=1"
if not defined VICTORY_CARD_STEPS set "VICTORY_CARD_STEPS=2"
if not defined VICTORY_INDIRECT_BATCH set "VICTORY_INDIRECT_BATCH=2"
if not defined VICTORY_MAP_THREADS set "VICTORY_MAP_THREADS=1"
if not defined VICTORY_CARD_AWAKE set "VICTORY_CARD_AWAKE=0"
if not defined VICTORY_SHOW_AFTER set "VICTORY_SHOW_AFTER=1"
rem A constant, not the frame estimate: walking into a bright doorway raised
rem the estimate and washed the whole frame out. constant:1.0 is even light.
if not defined VICTORY_AMBIENT set "VICTORY_AMBIENT=constant:0.8"
rem Texture write-guard + 1/8 rotating hash (`VICTORY_TEXTURE_GUARD=1`) avoids
rem rehashing ~288 MB of textures every frame (~48 ms CPU). Set to 0 only if
rem skin/phone texture artifacts appear.
if not defined VICTORY_TEXTURE_GUARD set "VICTORY_TEXTURE_GUARD=1"
rem Unlock the title's 30 FPS console cap (16.667 = 60 FPS, 8.333 = 120 FPS,
rem 0 = uncapped, 33.333 = 30 FPS). Simulation timing stays at 1.00x.
if not defined VICTORY_FRAME_INTERVAL_MS set "VICTORY_FRAME_INTERVAL_MS=16.667"
rem Prepare submissions on the dedicated victory-submit thread even while
rem THIN=0 and JOIN_PARTS=0 stay off on NVIDIA.
if not defined VICTORY_ASYNC_SUBMIT set "VICTORY_ASYNC_SUBMIT=1"
rem Low-contention write-guard/journal ports and parallel write-watch/landing.
if not defined VICTORY_PORT_GUARD set "VICTORY_PORT_GUARD=1"
if not defined VICTORY_PORT_JOURNAL set "VICTORY_PORT_JOURNAL=1"
if not defined VICTORY_PORT_RT set "VICTORY_PORT_RT=1"
if not defined VICTORY_ASK_SPREAD set "VICTORY_ASK_SPREAD=1"
if not defined VICTORY_WIDE_SPIN set "VICTORY_WIDE_SPIN=200"
if not defined VICTORY_LAND_SKIP set "VICTORY_LAND_SKIP=1"
rem Disable driver background shader recompilation threads (~20% frame drag).
if not defined VICTORY_D3D12_BACKGROUND set "VICTORY_D3D12_BACKGROUND=0"
rem Asynchronous list translation (THIN=1) with inline decoration bake
rem ordering (VICTORY_THIN_BAKE=2 default) prevents face/skin baking races.
if not defined VICTORY_THIN set "VICTORY_THIN=1"
if not defined VICTORY_JOIN_PARTS set "VICTORY_JOIN_PARTS=16"
if not defined VICTORY_JOIN_LISTS set "VICTORY_JOIN_LISTS=64"
if not defined VICTORY_SUBMIT_PRIORITY set "VICTORY_SUBMIT_PRIORITY=2"
rem Renderer ports 1 & 5 stay opt-in: on 8 GB NVIDIA cards PORT_CBV=1 can drop
rem road surfaces and PORT_CONSTANTS+PORT_CBV can raise a C++ exception (#15).
if not defined VICTORY_PORT_CONSTANTS set "VICTORY_PORT_CONSTANTS=0"
if not defined VICTORY_PORT_CBV set "VICTORY_PORT_CBV=0"
if not defined VICTORY_LIBRARY_STORE_LATER set "VICTORY_LIBRARY_STORE_LATER=1"
if not defined VICTORY_PIPELINE_WAIT_MS set "VICTORY_PIPELINE_WAIT_MS=0"
if not defined VICTORY_UPLOAD_AHEAD set "VICTORY_UPLOAD_AHEAD=1"
rem Package F: keep shader writes to >=1 MiB write-combined buffers on the card,
rem enable early depth-stencil, move window buffers to VRAM, coalesce card steps,
rem cut guard fault overhead, keep helpers hot and prioritized, and avoid tiled
rem mip overhead on high-VRAM GPUs.
if not defined VICTORY_WC_NO_BACK set "VICTORY_WC_NO_BACK=1"
if not defined VICTORY_WC_NO_BACK_MIN_KB set "VICTORY_WC_NO_BACK_MIN_KB=1024"
if not defined VICTORY_EARLY_DEPTH set "VICTORY_EARLY_DEPTH=1"
if not defined VICTORY_CARD_WINDOWS_MB set "VICTORY_CARD_WINDOWS_MB=1024"
if not defined VICTORY_STORE_BESIDE set "VICTORY_STORE_BESIDE=1"
if not defined VICTORY_GUARD_HOT set "VICTORY_GUARD_HOT=0"
if not defined VICTORY_HELPER_PRIORITY set "VICTORY_HELPER_PRIORITY=1"
if not defined VICTORY_PASSES_HOT set "VICTORY_PASSES_HOT=400"
if not defined VICTORY_PLACED_READS set "VICTORY_PLACED_READS=1"
if not defined VICTORY_CARD_STEPS_JOIN set "VICTORY_CARD_STEPS_JOIN=4096"
if not defined VICTORY_LEVELS_ON_DEMAND set "VICTORY_LEVELS_ON_DEMAND=0"
if not defined VICTORY_RIPE_BLOCKS set "VICTORY_RIPE_BLOCKS=0"
if not defined VICTORY_TEXTURE_CATCHUP set "VICTORY_TEXTURE_CATCHUP=0"
if not defined VICTORY_TEXTURE_STAGE_MS set "VICTORY_TEXTURE_STAGE_MS=16"
if not defined VICTORY_CARD_BUFFERS_MIN_KB set "VICTORY_CARD_BUFFERS_MIN_KB=64"
if not defined VICTORY_LAND_THREADS set "VICTORY_LAND_THREADS=8"
if not defined VICTORY_UNDER_THREADS set "VICTORY_UNDER_THREADS=8"
rem Package G (proven zero-stutter defaults): lock-free LDS spin-wait
rem (lds_order_v2), GPU batched rehash/compare, fresh-open & prelude-pool
rem reuse, and early descriptor heap sync. Experimental switches
rem (UPLOAD_QUEUE, SEND_BESIDE, SNAP_BESIDE, RYZEN_PREP, SUBMIT_CORE,
rem INDIRECT_MERGE, TABLE_SAME, THIN_COALESCE) stay opt-in (0) to avoid
rem Windows 10 WDDM cross-queue/scheduler stutters.
if not defined VICTORY_CARD_BATCH set "VICTORY_CARD_BATCH=1"
if not defined VICTORY_FRESH_OPEN set "VICTORY_FRESH_OPEN=1"
if not defined VICTORY_PRELUDE_POOL set "VICTORY_PRELUDE_POOL=1"
if not defined VICTORY_HEAP_SYNC_FIRST set "VICTORY_HEAP_SYNC_FIRST=1"
if not defined VICTORY_UPLOAD_QUEUE set "VICTORY_UPLOAD_QUEUE=0"
rem Package H (CPU & texture-pass optimizations): early clean-buffer sifting
rem before write-watch, zero-copy AVX2 in-place descriptor sync with fine
rem 2-page chunks, lock-free TextureQueue marks, skip host-rendered textures in
rem CPU pass, re-clear tabled slots, and per-frame texture pass time cap.
if not defined VICTORY_FRONT_SIFT set "VICTORY_FRONT_SIFT=1"
if not defined VICTORY_FLUSH_SIFT set "VICTORY_FLUSH_SIFT=1"
if not defined VICTORY_SYNC_IN_PLACE set "VICTORY_SYNC_IN_PLACE=1"
if not defined VICTORY_SYNC_FINE set "VICTORY_SYNC_FINE=1"
if not defined VICTORY_QUEUE_MARKS set "VICTORY_QUEUE_MARKS=1"
if not defined VICTORY_QUEUE_HOST_TEXTURES set "VICTORY_QUEUE_HOST_TEXTURES=0"
if not defined VICTORY_TABLED_REREAD set "VICTORY_TABLED_REREAD=1"
if not defined VICTORY_TEXSPK_PASS_MS set "VICTORY_TEXSPK_PASS_MS=8"
if not defined VICTORY_SKIP_PIPELINES set "VICTORY_SKIP_PIPELINES=02384a60fda6f2d0,731a39171b568298"
rem Package I (Waves I1 + I2): deterministic static sampler order, zero-freeze
rem copy-on-write soft views, 16 MiB PC texture block pool + 64 KiB small
rem alignment, prelude texture uploads + deferred new-slot visibility, specular
rem reflection fallback, and mono audio DSP convolution.
if not defined VICTORY_SAMPLER_ORDER set "VICTORY_SAMPLER_ORDER=1"
if not defined VICTORY_SOFT_VIEWS set "VICTORY_SOFT_VIEWS=copies"
if not defined VICTORY_POOL_SMALL set "VICTORY_POOL_SMALL=0"
if not defined VICTORY_PRELUDE_UPLOADS set "VICTORY_PRELUDE_UPLOADS=1"
if not defined VICTORY_SHOW_NEW_LATER set "VICTORY_SHOW_NEW_LATER=1"
if not defined VICTORY_AMBIENT_SPECULAR set "VICTORY_AMBIENT_SPECULAR=1"
if not defined VICTORY_DSP_CONVOLVE set "VICTORY_DSP_CONVOLVE=1"
rem Package J (deep CPU optimizations): batched TextureQueue updates, below-normal
rem DirectStorage worker priority, batched descriptor copies/COM retirement, and
rem O(1) watch/card_steps lookups.
if not defined VICTORY_QUEUE_BATCH set "VICTORY_QUEUE_BATCH=1"
if not defined VICTORY_DSTORAGE_PRIORITY set "VICTORY_DSTORAGE_PRIORITY=-1"
rem Package K (recording & submit CPU walls): canonical placed views, persistent
rem cross-list buffer view cache, non-fresh table & thin-list coalescing, scaled
rem thin/wide worker pools, and parallel upload/snapshot overlap.
if not defined VICTORY_PLACED_NORMAL set "VICTORY_PLACED_NORMAL=1"
if not defined VICTORY_LIST_VIEWS_KEEP set "VICTORY_LIST_VIEWS_KEEP=1"
if not defined VICTORY_TABLE_SAME set "VICTORY_TABLE_SAME=1"
if not defined VICTORY_THIN_COALESCE set "VICTORY_THIN_COALESCE=1"
if not defined VICTORY_SEND_BESIDE set "VICTORY_SEND_BESIDE=1"
if not defined VICTORY_SNAP_BESIDE set "VICTORY_SNAP_BESIDE=1"
rem Keep GTA VI's 30 s hang watchdog alive during cold pipeline compilation.
if not defined VICTORY_POKE set "VICTORY_POKE=b99f876b74d4a77f@71b6330:1"
if not defined VICTORY_LOG if not defined RUST_LOG set "VICTORY_LOG=warn"
rem Series X, not S: on an 8 GB card series-s drops the head/skin meshes (faces
rem render as eyes and teeth only); series-x renders them. Verified 2026-11-26.
"%runner%" run "%VICTORY_GAME_DIR%\game_scarlett_master.exe" --console series-x --execute
exit /b %errorlevel%
