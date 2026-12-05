# Commands and debugging

The `victory` command line, its logging, and the switches of the diagnostics build. Taken from the README
of fxceless/victory-fork and upstream VIctory, whose descriptions of their own status are left out here.

## Getting started without the launcher

Requirements: Windows 10/11 x64, a CPU with AVX2, a Direct3D 12 GPU with shader model 6.6 and mesh shaders, Rust
(pinned in `rust-toolchain.toml`; rustup fetches it) and the MSVC C++ build tools ("Desktop development with C++").

A program needs several GiB of available Windows commit at startup. Check **Committed** under **Task Manager →
Performance → Memory**. If `crashes.log` reports Windows error 1455, close other applications or let the page
file grow, then retry.

```powershell
cargo xtask install-hooks                # asset-policy check on every commit
copy victory.example.toml victory.toml   # then set your paths (outside the repo)
cargo test --workspace                   # needs no game data
cargo run -p victory -- config           # check your paths
cargo build --release -p victory
target\release\victory.exe run <the program's folder or .exe> --execute
```

Saves, settings and `crashes.log` are kept under the data folder (default `%LOCALAPPDATA%\victory\data`), derived
data under the cache folder.

`VICTORY_WINDOW_MAX=1920x1080` limits the program's top-level window to that bounding box: smaller windows keep
their size, larger ones keep their proportions, and the monitor's work area still limits them. It scales the
displayed image; it does not change the console render resolution or the swap-chain buffers.

With no gamepad connected the keyboard is a pad while the program's window has focus (the launcher's "Controls"
sets keys and mouse):

| Keys | Pad |
|------|-----|
| W A S D / I J K L | left / right stick |
| arrows | D-pad |
| Enter, Backspace, X, Y | A, B, X, Y |
| Q / E, Z / C | shoulders, triggers |
| F / H | stick clicks |
| Esc, Tab | Menu, View |

## Commands

```
victory inspect <exe|dll> [--imports] [--exports]
victory census [paths...] [--missing] [--strict]
victory lib-exports <import.lib> [--list]
victory shader-info [paths...] [--verbose] [--disasm]
victory translate [paths...] [--validate] [--pipelines] [--list] [--jobs N]
victory run <exe> [--execute] [--unimplemented trap|zero] [--strict]
            [--console series-x|series-s] [-- <program arguments>]
victory caches [--delete]
victory upscaler-check [--device] [--present]
victory config
```

Logging: `VICTORY_LOG=victory_loader=trace,info` (a release build logs info and above).

### Windows shader-test validator

The shader tests use `dxil.dll` to validate Shader Model 6.6 containers. An older Windows SDK validator can load
but reject them with `Unknown shader model 'ps_6_6'`. Then use a current x64 validator from
[Microsoft's DirectX Shader Compiler releases](https://github.com/microsoft/DirectXShaderCompiler/releases) or a
current Windows SDK, and set its path for the test session:

```powershell
$env:VICTORY_DXIL = 'C:\tools\dxc\bin\x64\dxil.dll'
cargo test -p victory-shader --lib --locked -- --test-threads=1
```

Without this override the newest installed Windows SDK's `bin/<version>/x64/dxil.dll` is used, then the DLL search
path. It is a test dependency only; translated shaders do not need it at run time.

## Debugging

A release build has no debugging aids. Build them in with

```powershell
cargo build --profile diag -p victory --features diagnostics   # target\diag\victory.exe
```

The on/off switches below (`...=1`) are off when unset or set to `0`.

| Variable | Effect |
|----------|--------|
| `VICTORY_LOG=<target>=debug,...` | debug and trace output |
| `VICTORY_STACKS=20,60` | every thread's stack at those seconds |
| `VICTORY_WATCH=<rva>,...` | logs a u32 of the program's memory when it changes |
| `VICTORY_POKE=<rva>:<byte>,...` | writes a byte of the program's memory twice a second |
| `VICTORY_KEYS=30:Enter,35:X` | presses keys at those seconds, focus or not |
| `VICTORY_CRASH_SAVE=<rva>:<len>,...` | saves the program's memory to the cache folder on a crash |
| `VICTORY_CAPTURE=<dir>` | saves presented frames (powers of two, or `VICTORY_CAPTURE_FRAMES=<list>`) |
| `VICTORY_DUMP_TARGETS=1` | with the two above, saves every render target of those frames |
| `VICTORY_D3D12_DEBUG=1` | host debug layer |
| `VICTORY_D3D12_GBV=1` | with the above, GPU-based validation (bad descriptor use reported, not faulted; slow) |
| `VICTORY_D3D12_DRED=1` | on a GPU failure, the allocation hit and the commands in flight |
| `VICTORY_PIPELINE_WAIT_MS=24` | the per-frame wait for background pipeline creation (default 100 ms); a draw can be omitted until its pipeline is ready |
| `VICTORY_SKIP_PIPELINES=<hash>,...` | omit draws and dispatches, indirect ones too, whose pipeline contains a listed 16-digit shader hash |
| `VICTORY_GPU_TIMING=1` | each list of a submission run and timed on its own; slow lists logged with their slowest commands |
| `VICTORY_D3D12_WARP=1` | host device on the software adapter (slow; cannot reset the driver) |
| `VICTORY_SHADER_LOOP_LIMIT=<n>` | translated shader loops stop after `n` iterations per lane instead of 2^20 (own shader cache entries) |
| `VICTORY_AUDIO_CAPTURE=<file.wav>` | records what the program plays (our process only) |
| `VICTORY_XMA_DUMP=<dir>` | saves the first 32 XMA voices' context and input |

Every build appends crashes and host GPU failures to `crashes.log` in the program's data folder. Captures and
dumps are made from your own files: keep them on your PC and never attach them to an issue.
