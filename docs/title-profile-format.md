# Title profiles

The engine is generic: a translator of console and system interfaces. What it knows of one title (where to patch its executable, which of its shaders play which role for the engine, and data tables) lives in a **title profile**, a file kept outside this repository. The engine reads one at start if one is there; without one, it runs the title as generically as it can, and every feature that needs the profile is off (said once in the log).

This repository holds the engine side only: the reader (`crates/victory-profile`), the roles it knows, the refusal rules, and tests with a made-up executable. It holds no profile of any real title.

## Where a profile is looked for

In order, the first that has a `profile.toml` for this executable:

1. the folder named by `VICTORY_TITLE_PROFILE_DIR`;
2. the folder of the title's executable;
3. `%LOCALAPPDATA%\foxhound\profiles\<hash>`, where `<hash>` is the BLAKE3 hash of the executable's file in hex.

A profile found for another executable is passed by, with a line. The launcher's **Load title profile…** button runs `victory title-profile install <profile.toml> <executable>`: the chosen profile is checked against the executable (another version, or a malformed profile, is refused and nothing is copied), then it and the table files beside it are copied into the third place. `victory title-profile status <executable>` prints one line (`loaded`, `other-version`, `refused`, `not-loaded`), which the launcher shows; without a profile loaded it greys the options that need one. The shader commands take the executable from `VICTORY_TITLE_EXE` (the launcher sets it), else the folder they are given.

## The file

`profile.toml`, plain text, with binary tables beside it:

```toml
format = 1

[image]
blake3 = "…64 hex digits…"     # the executable's file

[[patch]]
group = "some_group"            # applied all or nothing
offset = 0x1234                 # in the executable's image, as loaded
stock_len = 8                   # bytes checked from offset (default: as many as `replace` has)
stock_blake3 = "…64 hex…"       # BLAKE3 of those bytes; or stock = "…hex…", the bytes themselves
replace = "b8 {rate:u32} .. 90" # a template: hex bytes, `..` keeps a byte, {value:width} the engine fills in

[[place]]                       # an offset read while running (diagnostics), never written
name = "some_place"
offset = 0x5678                 # or value = 0x48, a number

[[shader]]
role = "bake"                   # what the engine does with it
hash = "0123456789abcdef"       # the engine's 16-hex id of the program
# or, for shaders known by name:
# name_len = 24
# name_fnv = "…16 hex…"         # FNV-1a 64 of the name

# or by the 16-byte digest the shader's container carries:
# digest = "…32 hex…"

[[code_patch]]                  # a patch of a shader's own code before translation
role = "tiled_light_writers"
digest = "…32 hex…"             # or hash = "…16 hex…"
offset = 0x40                   # in the program
expect = "…hex…"                # the bytes there; a shader that differs is left alone
replace = "…hex…"               # as many bytes as `expect`

[[table]]
name = "bcpack"
file = "bcpack-tables.dat"     # beside profile.toml
blake3 = "…64 hex…"
```

Unknown keys refuse the file (a misspelling is not silently ignored).

## Patch templates and the values the engine fills in

A patch's `replace` is a template. Each value is written little-endian, and only the engine fills it in, from its own settings, never from the profile:

| Value | Width | What it is |
|---|---|---|
| `rate` | u32 | the frame rate the program is given (`VICTORY_FRAME_INTERVAL_MS`, `VICTORY_TITLE_FPS`); 0 for no limit |
| `sim_rate` | u32 | the rate its shortest timer step is made of: `rate`, or 1000 for no limit |
| `output_width`, `output_height` | u32 | the display mode of a native output |
| `scanout_bytes` | u32 | the scanout reservation for that mode (two tiled RGBA8 surfaces, rounded to 2 MiB) |
| `scene_scale` | f32 | the scene's scale of the output |
| `upscaler_mode` | u8 | the FidelityFX quality mode (0 native AA to 4 ultra performance) |
| `upscaler_scale` | f32 | that mode's scale |

The engine applies these groups when asked: `native_output` and `scene_scale` for a native output (`VICTORY_NATIVE_1440P`, `VICTORY_NATIVE_ULTRAWIDE`, `VICTORY_RENDER_1080P`), `upscaler_path` for the upscaler route (DLSS, FSR in its place, `VICTORY_FSR_PATH`), and `frame_rate` for a frame rate. A group is applied all or nothing: every site's stock bytes are checked first, and nothing is written if one differs or if the group asks for a value the run has not given. A template value the engine does not know refuses that group (not the profile); a width other than the value's own refuses the profile. Without a profile, or without the group, the program keeps its own output, upscaling and frame rate, and the run says so once.

A group writes every one of its sites each time it is applied, whatever the values. For some values a site's result can equal what the program already holds there, or a site can redirect a load to a literal holding the same value the stock constant holds. The engine does not skip such sites, because a rule that skips sites for particular values would be logic about one program. The program behaves the same, but its image is not byte for byte what code that skipped those writes made. Profiles are checked against such code by behaviour, not by bytes alone, where this applies.

## Roles

A role names what the engine does with a shader, never what the title calls it:

| Role | The engine… |
|---|---|
| `bake` | uploads the textures it picks by index before it draws |
| `bake_geometry` | treats it as the geometry stage of a bake |
| `interface_composite` | takes the picture before it as the scene without the interface (frame generation) |
| `scene_kernel_64` | runs it 64 lanes wide |
| `leave_out` | does not run it by default (`VICTORY_LEAVE_OUT` adds hashes; `VICTORY_LEAVE_OUT_PROFILE=0` runs the role's shaders) |
| `early_pipeline` | makes its pipeline early |
| `face_shapes` | gives it the blend-shape map made at creation |
| `ambient.*` | uses it for the stand-in for indirect light (each sub-role one input) |
| `water.*` | applies the water fixes to it; `water.leave_out`: does not run it with `VICTORY_WATER_LEAVE_OUT=1` (the launcher's water setting "nopatches") |
| `pass.*` | counts it in the culling census under that number (`pass.0` to `pass.8`) |

The translator's roles (`scene_kernel_64`, `wave_wide`, `wave_wide_refused`, `tile_list_append`, `tiled_light_writers`, `tile_list_local_plain`, `shadow_rays`) and code patches decide how shaders are translated: the profile's translation key (a digest of those alone, with the format number) is part of the shader cache's key, so a profile that changes a translation translates anew, and one that changes only other roles does not. The run and the shader commands (`victory shaders`, `victory warm`) read the same profile in the same way.

Other roles: `scene_input` (pipelines made at creation), `rt_resolve` and `probe_ray_activation` (left out of cold pipeline making), `cull_census` (a diagnostic count).

A role the engine does not know is left out with a line, not an error.

## Refusals

- **Another executable:** the whole profile is refused.
- **Another format number:** the whole profile is refused (read before the rest, so a newer format with new keys is said as such).
- **Patch sites that overlap**, in one group or in two: the whole profile is refused.
- **A table file that is not a plain name** beside the profile (a folder, a drive, a stream): the whole profile is refused.
- **A patch group whose stock bytes differ** at any of its sites (or cannot be read): the group is skipped whole; nothing of it is written. Other groups are checked on their own.
- **A table whose file is missing or hashes otherwise:** refused; the feature that needs it is off.
- **A malformed entry:** the whole profile is refused, with the entry named.

Every line says file names and hashes, never title words.

## Making a profile

A profile is made by whoever has the knowledge of a title, from the values that title needs. It is not part of this repository, and none is distributed from here.
