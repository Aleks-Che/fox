# Status

What has been measured, what is known to be wrong, and what changed recently. The README links here.

## Measured

Tested on a 12 GB RTX card with 32 GB RAM (Windows 11, an SSD); Series X profile,
2560x1440 output, DLSS Quality, no Frame Generation, every pipeline compiled before the run (a second start, not
a first). The program tested runs at a fixed 30 fps (33.3 ms a frame).

| | Measured (2026-11-28, one 26-minute run through the launcher) |
|---|---|
| Gameplay, 20 minutes | median 33.3 ms, mean 34.4 ms; 97 of 1,175 seconds at 40 ms or more, the worst 50 ms |
| Heavy scenes | median 33.4 ms, mean 36.4 ms; 47 of 256 seconds at 40 ms or more |
| First 40 s after the start | mean 36.8 ms |
| Memory | flat for 25 minutes: 27 GB committed (keep the page file on), 14 to 21 GB of RAM in use, 11.7 GB of VRAM on the 12 GB card |

Later releases were measured in shorter runs (6 to 10 minutes, and 80-second runs that log every frame's time);
their frame times matched these within the runs' scatter. A scene cut still costs single long frames (in one
80-second run, 150 of 2,487 frames over 50 ms after the first cut, the cut itself one frame of 3.3 s).

**It is not a stable 30 fps yet.** Both sides hold frames back. The layer's submitting thread prepares every
frame's work, and in heavy frames copying the program's changed buffers has cost it 17 to 25 ms a frame; in the
latest runs the card is the limit, and that thread waits 14 to 17 ms a frame for it. Both are the work ahead.

What is known to be wrong:

- **No ray tracing.** Ray tracing done in a program's own compute shaders is off by default (`VICTORY_BVH_BUILDER=1`
  turns it on: about 3 fps and a broken picture today). An estimate stands in for indirect light and for
  reflections on opaque surfaces and glass: interiors are lit, reflections are blurry, dark areas can be too dark
  (launcher: "Dark areas"). Reflections on water show the sky only.
- **First run:** each pipeline is compiled by the driver the first time it is drawn: for about a minute per new
  scene the picture runs at a few frames a second and objects are missing. Once per scene. After an update of
  foxhound or of the graphics driver, or from a new folder, the driver compiles them all again on the loading
  screen (16 minutes for 88,604 pipelines here; "Skip" starts without waiting).
- **Start:** the picture stands still for 1 to 2 s at the first 3D frame, and the first frames can be too dark.
- **Reported, not reproduced here:** all-white frames with only the HUD, objects that show or vanish for an
  instant, blocky faces, dark patches on water.
- **Video textures** shown in bright surroundings are far too dark; which input differs from the console is not
  found yet.
- **Left out:** two of the tested program's passes are left out when its title profile names them (role
  `leave_out`): one smeared blocks of pixels, the other cost 5.6 ms of GPU a frame. **Without a title profile they
  run**, so expect the smeared blocks and a slower frame; `VICTORY_LEAVE_OUT=<16-hex hash>,...` leaves out passes
  by hash by hand. Other features that need the profile (the light estimate, the bake uploads, the picture without
  the interface for frame generation, the water fixes' leave-out) are off without one; the log says so once each.
- **Frame rate:** see above. The launcher's 40 and 60 fps settings tell the program to run faster; the layer does
  not reach them. DLSS Frame Generation shows twice the frames the program renders.
- **Also reported:** soft surface textures, flicker at the draw distance, objects that load only when near (with
  under 3 GB of RAM free the layer throttles its texture prefetch: close other programs).
- Long play is tested less than the first hour. Frame-generation tools that work on the window from outside
  (Lossless Scaling) see uneven frame times.

Still open: dark patches on some surfaces; 8 GB cards run short of memory (issue #68); in dense frames the frame
rate drops into the mid 20s on a 12 GB card.

## Recent changes

Each release's notes ([Releases](https://github.com/readmet3xt-lab/foxhound/releases)) give the details and
measurements. In short, since the first public build:

- **Shader translation:** four kinds of the console's float instructions (max, min, median of three and the
  "0 times anything is 0" multiply) are written as the card's own instructions where they give the console's
  results to the bit: 8 to 10 ms less GPU time in heavy lighting near the card's memory limit
  (`VICTORY_HOST_FLOAT=0` turns it off). 64-lane compute programs on 32-lane NVIDIA waves keep each wave together
  through loops, set up and bound their shared memory and keep shared-memory atomics in loops right
  (`VICTORY_LOOPS_WAVE`, `VICTORY_LDS_FIRST_INIT`, `VICTORY_LDS_BOUNDS`, `VICTORY_LDS_LOOP_ATOMICS`); transmission on
  wave32 cards (PR #16, by JokerAttack); bake draws translated at the program's call (`VICTORY_THIN_BAKE`, issue #17,
  edsuuu and MrEjecutor); a probe pass the light estimate needs runs (`VICTORY_ACTIVATE_RAYS`, issue #2), and its
  leftovers no longer tint the estimate (Ahyildiz, after Belobug).
- **Submission thread:** the next submission is prepared while one is sent (PR #80, by Grein); released objects go
  to a thread of their own (`VICTORY_BURY_ASIDE`); single-channel textures are uploaded again only when their bytes
  changed (`VICTORY_PLANE_SAME`); write faults and plane uploads no longer wait on Windows or the mapping lock
  (`VICTORY_FAULT_ASK`, `VICTORY_PLANE_PIN`); single stores into guarded memory are done beside the guard
  (`VICTORY_STORE_BESIDE`, `VICTORY_GUARD_HOT`); change checks run in one pass per resource (VIctory-NVIDIA 330d1c27);
  fewer locks and allocations, a 16 MiB block pool for textures in PC memory and AVX2 streaming copies (PR #36, by
  Dilim0n); speed work from [VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA) and its
  contributors (AVX2 compares, a lock-free check for pending card writes, narrower write-watch holds, fewer
  allocations per draw, pooled compare buffers, no pipeline-library save in a burst of new pipelines).
- **Video memory:** no new textures while the card is within 256 MB of its budget (`VICTORY_ROOM_REAL`, issues #27,
  #29); a texture the card has no room for is made in PC memory (`VICTORY_TEXTURES_IN_PC`, issues #5, #15, #19) and
  moved back once there is room (`VICTORY_TEXTURES_BACK`); the launcher's "Auto" loads every detail level; looks for
  textures to let go no longer slow down over a long session (issue #12).
- **Memory:** leftover bytes in unused fields of the views a program places in memory are cleared, which ended a
  leak of about 3 GB every 20 minutes; the driver's helper lists are pooled (about 190 alive instead of 1,100); the
  log names every resource or heap a program could not get (issue #9).
- **Pipelines:** static samplers are given to the driver in one fixed order in every process, so its shader cache
  finds the pipelines again on the next start (`VICTORY_SAMPLER_ORDER`); the launcher compiles every pipeline earlier
  runs used, with the run's own switches; the last whole picture stays while a new scene's pipelines compile
  (`VICTORY_FIRST_HOLD`); pipeline names hashed with fewer copies (PR #22, by Jineggegg); the shader cache's key
  includes the switches that change a translation (PR #25, by tv7).
- **DLSS:** DLSS and Frame Generation on the Series S profile, Multi Frame Generation 3x to 6x on RTX 50 cards
  (untested here), latency markers at the program's frame start and end; DLSS works when the NVIDIA app overrides its
  mode (issue #10); the card with the most memory of its own is used everywhere (`VICTORY_ADAPTER`, issue #14).
- **Audio:** the console audio DSP's mono 1024-frame convolutions are computed (port of Yve's work in
  VIctory-NVIDIA `eca45ac`; `VICTORY_DSP_CONVOLVE=0` turns it off, `VICTORY_DSP_GAIN` sets the level). Stereo and
  512-frame streams still give zeros.
- **System:** an async call's status is published before a waiter can miss it (PR #23, by Jineggegg); write faults
  no longer take the guards lock (`VICTORY_FAULT_UNLOCKED`, issue #8); a frame recorder capture is given up after
  `VICTORY_RECORD_LIMIT_S` (issue #18); a frame-time line in the log (median, p95, p99, longest, frames over 50 and
  100 ms each second; port of shawn's change).
- **Launcher:** scales with the display above 100 % (issue #38); DLSS Balanced and 30 fps by default; FSR 3 frame
  generation with FidelityFX SDK 2.3.0's DLLs (PR #77, by kc01-8); Sony pads over raw HID and Windows kept awake
  (PR #59); Windows 10 through a D3D12 runtime folder (PR #26), and a plain message where it is missing; Wine/Proton
  keeps pipelines between starts (PR #66); warnings for a page file too small or unable to grow (issue #9) and for
  RAM and page file under 52 GB; "Cache folder", "Recommended settings" and "Profile" (issue #11); a changed
  executable that ends early is named, with the unchanged copy beside it (issue #6); a folder is accepted where an
  `.exe` was expected.
- Ported from other forks (see *Credits*): BC7 textures with rotation bits decoded right, raw buffer views kept
  inside their buffers, descriptor slots given back to the right heap.

## Frame rates reported by testers

Both the processor and the card set the frame rate. Reports from the first public build (not measured by us):

| GPU | CPU | RAM | Reported |
|---|---|---|---|
| RTX 4070 Ti | Ryzen 7 9800X3D | 48 GB | "nice frames", playable |
| RTX 4070 SUPER | Ryzen 7 5800X3D | 32 GB DDR4 | about 30 fps, frequent stutter |
| RTX 4070 SUPER | Core i5-12600KF | 32 GB DDR4 | 10-15 fps at first, 30 later |
| RTX 4090 | not given | 64 GB | below 30 half of the time, some stutter |
| RTX 3080 12 GB | Ryzen 7 5700X | 32 GB DDR4 | about 15 fps |
| RTX 2080 SUPER | Ryzen 5 2600 | not given | about 12 fps |
| RX 9060 XT 16 GB | Ryzen 5 7500F | 32 GB DDR5 | 10-25 fps |

