use std::path::Path;

use anyhow::{Context, Result};

use crate::{Console, Unimplemented};

#[path = "run/display.rs"]
mod display;
#[cfg(any(windows, test))]
#[path = "run/prompts.rs"]
mod prompts;
#[cfg(windows)]
#[path = "native_1440p.rs"]
mod native_1440p;

#[cfg(any(windows, test))]
const SKIP_CPU_CHECK_ENV: &str = "VICTORY_SKIP_CPU_CHECK";

#[cfg(any(windows, test))]
fn skip_cpu_check(value: Option<&str>) -> bool {
    value == Some("1")
}

#[cfg(any(windows, test))]
fn check_cpu_features_with(has_avx2: bool, skip_env: Option<&str>) -> Result<()> {
    if has_avx2 || skip_cpu_check(skip_env) {
        return Ok(());
    }
    anyhow::bail!(
        "this CPU does not support AVX2, which Xbox Series titles require; \
         set {SKIP_CPU_CHECK_ENV}=1 to bypass this check (for example under CPU emulation such as Intel SDE)"
    );
}

/// Pre-flight check before executing title code: Xbox Series binaries are
/// compiled for Zen 2 and require AVX2.
#[cfg(windows)]
fn check_cpu_features() -> Result<()> {
    #[cfg(target_arch = "x86_64")]
    let has_avx2 = std::arch::is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    let has_avx2 = true;
    let skip = std::env::var(SKIP_CPU_CHECK_ENV).ok();
    check_cpu_features_with(has_avx2, skip.as_deref())
}

/// Explains why 1440p / DLSS patching refused a modified executable, and
/// names any unchanged retail copy beside it.
#[cfg(windows)]
fn changed_copy(exe: &Path) -> String {
    let len = std::fs::metadata(exe).map_or(0, |m| m.len());
    let stem = exe
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let stock = exe
        .parent()
        .and_then(|dir| std::fs::read_dir(dir).ok())
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|p| {
            p.as_path() != exe
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.to_ascii_lowercase().starts_with(&stem))
                && std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() == len)
        })
        .find(|p| {
            std::fs::read(p)
                .is_ok_and(|bytes| blake3::hash(&bytes).to_hex().as_str() == native_1440p::RETAIL_BUILD)
        });
    match stock {
        Some(stock) => format!(
            "{} is not the unchanged retail executable: it was changed in place. The unchanged one is {}: copy it back over the changed one, or turn 1440p/DLSS off.",
            exe.display(),
            stock.display()
        ),
        None => format!(
            "{} is not the unchanged retail executable of version 1.0.2.1. 1440p output and DLSS need the unchanged file: restore it, or turn 1440p/DLSS off.",
            exe.display()
        ),
    }
}

#[cfg(windows)]
pub(crate) fn title_executable(given: &Path) -> Result<std::path::PathBuf> {
    if !given.is_dir() {
        anyhow::ensure!(
            given.exists(),
            "{} does not exist: give the title's executable, or the folder it is in",
            given.display()
        );
        return Ok(given.to_path_buf());
    }
    let mut exes: Vec<std::path::PathBuf> = std::fs::read_dir(given)
        .with_context(|| format!("listing {}", given.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().is_some_and(|x| x.eq_ignore_ascii_case("exe")))
        .collect();
    exes.sort();
    let game = |p: &std::path::PathBuf| {
        p.file_name()
            .is_some_and(|n| n.to_string_lossy().to_ascii_lowercase().starts_with("game"))
    };
    if exes.len() > 1 && exes.iter().filter(|p| game(p)).count() == 1 {
        exes.retain(game);
    }
    match exes.as_slice() {
        [one] => Ok(one.clone()),
        [] => anyhow::bail!(
            "{} is a folder with no executable in it: give the title's executable, or the folder it is in",
            given.display()
        ),
        _ => anyhow::bail!(
            "{} is a folder with {} executables in it: give the title's own",
            given.display(),
            exes.len()
        ),
    }
}

#[cfg(windows)]
pub fn run(
    exe: &Path,
    unimplemented: Unimplemented,
    strict: bool,
    execute: bool,
    console: Console,
) -> Result<()> {
    use std::sync::Arc;
    use victory_hle::{HleResolver, HostPolicy};
    use victory_loader::{BindReport, UnimplementedPolicy, WithTitleDlls};

    if execute {
        check_cpu_features()?;
    }
    // A title that relaunched itself: the old process must be gone first.
    victory_hle::modules::lifecycle::wait_for_previous();
    // Opt-in DPI awareness before any window/monitor queries.
    victory_hle::modules::lifecycle::dpi_aware();
    let cfg = victory_core::Config::load()?;
    // Ensure `victory_gpu::stall` knows the resolved data directory so
    // `stalls.log` is written even when `VICTORY_DATA_DIR` was not set in env.
    if std::env::var_os("VICTORY_DATA_DIR").is_none_or(|v| v.is_empty()) {
        // SAFETY: no worker or title threads have been spawned yet.
        unsafe { std::env::set_var("VICTORY_DATA_DIR", &cfg.data_dir) };
    }
    // Accept `VICTORY_STRETCH=1` as an alias for `VICTORY_FIT_BARS=0`.
    if display::stretch_asked(
        std::env::var("VICTORY_STRETCH").ok().as_deref(),
        std::env::var("VICTORY_FIT_BARS").ok().as_deref(),
    ) {
        // SAFETY: no worker or title threads have been spawned yet.
        unsafe { std::env::set_var("VICTORY_FIT_BARS", "0") };
    }
    // DLSS and frame generation (`VICTORY_DLSS`, `VICTORY_FRAMEGEN`): Streamline
    // is loaded before anything of the title or the host GPU, and fails soft;
    // only if it offers one of them does the title render through its
    // FidelityFX path, which DLSS takes over (`native_1440p::prepare_upscaler`).
    let asked = victory_hle::streamline::Asked::from_env().map_err(anyhow::Error::msg)?;
    let available = victory_hle::streamline::init(&asked);
    // `VICTORY_FSR_PATH=1`: the title's FidelityFX path at VICTORY_DLSS_MODE's
    // scale with its own FidelityFX upscaling (no Streamline).
    let fsr_path = std::env::var_os("VICTORY_FSR_PATH").is_some_and(|v| v == "1");
    let upscaler = (available.dlss
        || available.framegen
        || available.fsr_upscale
        || available.fsr_framegen
        || fsr_path)
        .then_some(asked.mode);
    if fsr_path && !asked.any() {
        println!(
            "upscaling      the title's own FidelityFX at the {} scale (VICTORY_FSR_PATH=1)",
            asked.mode.name()
        );
    }
    if asked.any() {
        println!(
            "upscaling      {}, frame generation {}{}",
            if available.dlss {
                "DLSS on"
            } else if available.fsr_upscale {
                "AMD FSR in DLSS's place"
            } else if asked.dlss {
                "DLSS asked, not available"
            } else {
                "DLSS off"
            },
            if available.framegen {
                "on"
            } else if available.fsr_framegen {
                "AMD FSR on"
            } else if asked.framegen || asked.fsr_framegen {
                "asked, not available"
            } else {
                "off"
            },
            upscaler
                .map(|m| format!(", scene at the {} scale ({})", m.name(), m.scale()))
                .unwrap_or_default()
        );
    }
    let found = title_executable(exe)?;
    let exe = found.as_path();
    let original = std::fs::read(exe).with_context(|| format!("reading {}", exe.display()))?;
    let mut prepared = victory_loader::prepare(&original)?;
    let hash = prepared.original_hash.to_hex();
    match victory_game::identify(&hash) {
        Some(build) => println!("build          {} ({hash})", build.label),
        None => println!("build          unknown ({hash})"),
    }

    // Opt-in built-in ultrawide / any-resolution support (`VICTORY_ULTRAWIDE=1`,
    // VI-Ultrawide v0.1.9) OR automatic preset engagement (#933) when
    // `VICTORY_NATIVE_ULTRAWIDE=1`, `VICTORY_NATIVE_OUTPUT=3440x1440` (or 16:10
    // presets like `2560x1600`/`3840x2400`), or `VICTORY_OUTPUT=3440x1440` is
    // requested while `VICTORY_ULTRAWIDE` is unset (not explicitly `0`).
    // Bypasses `native_1440p::prepare_output` and disables `hud_layout` viewport
    // shifting so they do not fight over UI layout, while still allowing
    // `native_1440p::prepare_upscaler` unless `disable_upscaling = full`.
    let uw_env = std::env::var("VICTORY_ULTRAWIDE").ok();
    let native_uw_env = std::env::var("VICTORY_NATIVE_ULTRAWIDE").ok();
    let native_out_env = std::env::var("VICTORY_NATIVE_OUTPUT").ok();
    let output_env = std::env::var("VICTORY_OUTPUT").ok();
    let mut uw_auto_preset = false;
    let mut uw_opts = if uw_env.as_deref().is_some_and(|v| v.trim() == "1") {
        let dir = std::env::current_exe().ok().and_then(|p| {
            let parent = p.parent()?;
            if parent.join("uw-options.ini").is_file() {
                Some(parent.to_path_buf())
            } else {
                Some(parent.join("ultrawide"))
            }
        });
        let opts = match dir {
            Some(d) => victory_ultrawide::load_options(d),
            None => victory_ultrawide::Options {
                hosted: true,
                ..Default::default()
            },
        };
        Some(opts)
    } else if let Some((w, h)) = display::auto_ultrawide_preset(
        uw_env.as_deref(),
        native_uw_env.as_deref(),
        native_out_env.as_deref(),
        output_env.as_deref(),
    ) {
        uw_auto_preset = true;
        println!(
            "ultrawide      auto-enabled for {w}x{h} preset (set VICTORY_ULTRAWIDE=0 to opt out)"
        );
        Some(victory_ultrawide::Options {
            res: Some((w, h)),
            hosted: false,
            ..Default::default()
        })
    } else {
        None
    };
    if let Some(opts) = uw_opts.as_mut()
        && let Some(uw_fov) = guard_ultrawide_fov(opts, victory_hle::fov::any_chosen())
    {
        tracing::warn!(
            uw_fov,
            "ultrawide: ignoring uw-options.ini fov_scale because VICTORY_FOV_* is active (avoids double-scaling)"
        );
        eprintln!(
            "ultrawide      ignoring uw-options.ini fov_scale={uw_fov}: VICTORY_FOV_* is active"
        );
    }
    let upscaler = upscaler.filter(|_| {
        uw_opts
            .as_ref()
            .is_none_or(|o| o.disable_upscaling != victory_ultrawide::DisableUpscaling::Full)
    });

    // Native 1440p-tall / 16:10 / 3440x1440 ultrawide outputs instead of the
    // Series X's 4K one (`run/display.rs` + `native_1440p`): the patched image
    // goes to a folder of its own, beside the stock one.
    let render_1080p = std::env::var("VICTORY_RENDER_1080P").as_deref() == Ok("1");
    let ultrawide = std::env::var("VICTORY_NATIVE_ULTRAWIDE").as_deref() == Ok("1");
    let named = std::env::var("VICTORY_NATIVE_OUTPUT")
        .ok()
        .and_then(|v| display::named_output(&v))
        .filter(|_| !ultrawide);
    let native_output = uw_opts.is_none()
        && (render_1080p
            || ultrawide
            || named.is_some()
            || std::env::var("VICTORY_NATIVE_1440P").as_deref() == Ok("1"));
    let images = if native_output {
        anyhow::ensure!(
            matches!(console, Console::SeriesX),
            "1440p output needs the Series X profile"
        );
        let (width, height) = match named {
            Some(size) => size,
            None if ultrawide => (display::ULTRAWIDE_WIDTH, display::HEIGHT),
            None => (display::WIDTH, display::HEIGHT),
        };
        let wide_or_named = ultrawide || named.is_some();
        if upscaler.is_some() && render_1080p && !wide_or_named {
            println!(
                "display        VICTORY_RENDER_1080P is left out: VICTORY_DLSS_MODE sets the scene's size"
            );
        }
        let (w, h, render_scale) =
            display::scene_for(width, height, render_1080p && upscaler.is_none() && !wide_or_named);
        native_1440p::prepare_output(&mut prepared, width, height, render_scale).map_err(|e| {
            if victory_game::identify(&hash).is_some() {
                e
            } else {
                e.context(changed_copy(exe))
            }
        })?;
        // SAFETY: nothing else runs yet; the title and the display mode list
        // read these later.
        unsafe {
            std::env::set_var("VICTORY_DISPLAY_MODE", format!("{width}x{height}"));
            std::env::set_var("VICTORY_OUTPUT_SIZE", format!("{width}x{height}"));
            std::env::set_var("VICTORY_NATIVE_1440P", "1");
        }
        victory_gpu::hud_layout::set_native_output((width, height));
        match upscaler.map(|mode| (mode, native_1440p::prepare_upscaler(&mut prepared, mode))) {
            Some((mode, Ok(()))) => {
                let [rw, rh] = mode.render_size([width, height]);
                println!(
                    "display        {width}x{height} SDR, scene {rw}x{rh} through the title's FidelityFX path ({})",
                    mode.name()
                );
                let profile = match named {
                    Some((nw, nh)) => format!("{nw}x{nh}"),
                    None if ultrawide => "ultrawide".to_owned(),
                    None => "1440p".to_owned(),
                };
                cfg.cache_subdir(&format!("images/native-{profile}-upscaler-{}-sdr", mode.name()))?
            }
            other => {
                if let Some((_, Err(e))) = other {
                    println!(
                        "upscaling      the title's FidelityFX path was not patched in: {e:#}"
                    );
                }
                println!("display        {width}x{height} SDR, scene {w}x{h}");
                let sub = match named {
                    Some((nw, nh)) => format!("images/native-{nw}x{nh}-sdr"),
                    None if ultrawide => "images/native-ultrawide-sdr".to_owned(),
                    None if render_1080p => "images/1080p-to-1440p-sdr".to_owned(),
                    None => "images/native-1440p-sdr".to_owned(),
                };
                cfg.cache_subdir(&sub)?
            }
        }
    } else if let Some(mode) = upscaler {
        match native_1440p::prepare_upscaler(&mut prepared, mode) {
            Ok(()) => {
                println!(
                    "display        the title's output, scene at {} of it through its FidelityFX path ({})",
                    mode.scale(),
                    mode.name()
                );
                cfg.cache_subdir(&format!("images/upscaler-{}", mode.name()))?
            }
            Err(e) => {
                println!("upscaling      the title's FidelityFX path was not patched in: {e:#}");
                cfg.cache_subdir("images")?
            }
        }
    } else {
        cfg.cache_subdir("images")?
    };
    if uw_opts.is_some() {
        victory_gpu::hud_layout::ask_placement(0.0);
        victory_gpu::hud_layout::ask_scale(1.0);
    } else {
        if !native_output
            && let Some(size) = std::env::var("VICTORY_OUTPUT")
                .ok()
                .and_then(|spec| victory_loader::resolution::parse_output(&spec))
        {
            victory_gpu::hud_layout::set_native_output(size);
        }
        victory_gpu::hud_layout::init_from_env();
        if victory_gpu::hud_layout::virtual_hud() {
            eprintln!(
                "hud            VICTORY_EXPERIMENTAL_VIRTUAL_HUD=1 is not wired in this build; \
                 unset it to use VICTORY_HUD_PLACEMENT/VICTORY_HUD_SCALE"
            );
        } else if victory_gpu::hud_layout::native_output().is_some()
            && (victory_gpu::hud_layout::selected_edges()
                || (victory_gpu::hud_layout::selected_scale() - 1.0).abs() > f32::EPSILON)
        {
            let placement = if victory_gpu::hud_layout::selected_edges() {
                "edges"
            } else {
                "centered"
            };
            let scale_pct = (victory_gpu::hud_layout::selected_scale() * 100.0).round() as u32;
            println!("hud            minimap placement {placement}, scale {scale_pct}%");
        }
    }
    if let Some(dir) = std::env::var_os("VICTORY_PIPELINE_CACHE_DIR")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
    {
        match victory_core::ensure_outside_repo(&dir)
            .map_err(anyhow::Error::from)
            .and_then(|()| {
                std::fs::create_dir_all(&dir)
                    .with_context(|| format!("creating pipeline cache dir {}", dir.display()))
            }) {
            Ok(()) => {
                victory_gpu::pipeline::use_pipeline_cache(dir.clone());
                println!(
                    "pipelines      kept in {} (VICTORY_PIPELINE_CACHE_DIR)",
                    dir.display()
                );
            }
            Err(e) => tracing::warn!(
                "pipeline cache: {} cannot be used ({e:#}); using default cache/pipelines",
                dir.display()
            ),
        }
    }
    victory_hle::modules::d3d12x::use_shader_cache(cfg.cache_subdir("shaders")?);
    // Persistent BCPack decoded-result store (stays disabled unless `VICTORY_DSTORAGE_CACHE_GB > 0`).
    victory_hle::modules::dstorage::use_cache(cfg.cache_dir.join("dstorage"));
    let image = victory_loader::load(&prepared, &images)?;
    if let Some(opts) = uw_opts.as_ref() {
        match victory_ultrawide::apply_in_memory(image.base(), opts) {
            Ok(()) => {
                if let Some((w, h)) = opts.res {
                    println!("ultrawide      applied in memory ({w}x{h})");
                } else {
                    println!("ultrawide      applied in memory");
                }
            }
            Err(e) => eprintln!("ultrawide      not applied: {e}"),
        }
    }
    // The program is mapped from the copy `load` wrote: the file's bytes
    // and their patched copy are not read again, and were held for the
    // whole run (two blocks of 114.7 MB each for the title, in
    // physical memory: run 65's memory map).
    let image_name = prepared.file_name();
    drop(prepared);
    drop(original);
    victory_hle::runtime::set_main_image(image.base());
    victory_hle::runtime::set_image_path(image.base(), exe);
    println!(
        "mapped at      {:#x} (preferred {:#x})",
        image.base(),
        image.info().image_base
    );
    let resolver = HleResolver::new(if strict {
        HostPolicy::none()
    } else {
        HostPolicy::default()
    });
    let wanted = |dll: &str| title_dll(&resolver.host, dll);
    let title_dir = exe.parent().unwrap_or(Path::new("."));
    // A missing manifest leaves id 0 and no storage quota.
    let manifest =
        std::fs::read_to_string(title_dir.join("MicrosoftGame.config")).unwrap_or_default();
    let title = victory_hle::runtime::Title::from_manifest(&manifest);
    let storage = cfg.data_subdir(&format!("{:08X}/storage", title.id))?;
    println!(
        "title          {:08X}, storage {} ({} MB)",
        title.id,
        storage.display(),
        title.storage_bytes >> 20
    );
    // The console's fixed drives: the package as `G:`, temporary files `T:`.
    victory_hle::modules::files::mount_at('G', title_dir);
    let temp = cfg.data_subdir(&format!("{:08X}/temp", title.id))?;
    victory_hle::modules::files::mount_at('T', &temp);
    victory_hle::runtime::set_title(victory_hle::runtime::Title { storage, ..title });
    victory_hle::console::set(match console {
        Console::SeriesX => victory_hle::console::Console::SeriesX,
        Console::SeriesS => victory_hle::console::Console::SeriesS,
    });
    println!("console        {}", victory_hle::console::current().name());
    let dlls = victory_loader::load_title_dlls(image.info(), title_dir, &images, &wanted)?;
    for (name, dll) in &dlls {
        println!("title dll      {name} at {:#x}", dll.base());
        victory_hle::runtime::set_image_path(dll.base(), &title_dir.join(name));
    }
    let imported: Vec<&str> = image
        .info()
        .imports
        .iter()
        .map(|m| m.dll.as_str())
        .collect();
    let mapped: Vec<&str> = dlls.iter().map(|(name, _)| name.as_str()).collect();
    let absent = absent_title_dlls(&imported, &mapped, &wanted);
    if !absent.is_empty() {
        let message = format!(
            "{} not in {}, and neither the host nor VIctory provides {}: the package is \
             incomplete; copy every file of the package next to the executable",
            absent.join(", "),
            title_dir.display(),
            if absent.len() == 1 { "it" } else { "them" },
        );
        println!("missing dlls   {message}");
        // None of their imports can be bound, so the title stops at its first
        // call into one (Grand Theft Auto VI 1.0.2.1 at +0x2237178 during
        // System Init, #930) with nothing saying why. Stubs only if asked for.
        if execute && matches!(unimplemented, Unimplemented::Trap) {
            anyhow::bail!(
                "the title's own DLLs are missing: {message} (`--unimplemented zero` runs it anyway)"
            );
        }
    }

    let policy = match unimplemented {
        Unimplemented::Trap => UnimplementedPolicy::Trap,
        Unimplemented::Zero => UnimplementedPolicy::ReturnZero,
    };
    let with_dlls = WithTitleDlls {
        inner: &resolver,
        dlls: &dlls,
    };
    // The builder's two methods get wrappers when compacted sizes are
    // answered; every other import binds as before.
    let with_dlls = BuilderWatch(&with_dlls);
    // Optionally skip the title's Bink movies (`VICTORY_SKIP_BINK`/`SKIP_INTRO`):
    // the player-loop exports of the title's Bink DLL bind to wrappers that put
    // a skipped movie on its last frame; every other import binds as before.
    let with_dlls = victory_hle::modules::bink::SkipMovies { inner: &with_dlls };
    let show = |name: &str, report: BindReport| {
        println!(
            "bound          {name}: {} hle, {} host, {} title, {} missing",
            report.hle,
            report.host,
            report.title,
            report.missing.len()
        );
        for m in &report.missing {
            println!("  missing      {}!{}", m.dll, m.symbol);
        }
    };
    for (name, dll) in &dlls {
        show(name, dll.bind_imports(&with_dlls, policy)?);
    }
    let exe_name = exe.file_name().unwrap_or_default().to_string_lossy();
    // The title's FidelityFX calls go through ours when DLSS or frame
    // generation is on (bound as before otherwise).
    let interposed = victory_hle::modules::fidelityfx::Interpose { inner: &with_dlls };
    // Optionally stub `XboxBvhBuilder.dll` builds/copies/rehydrations/validations (`VICTORY_BVH_STUB=1`).
    let interposed = victory_hle::modules::xboxbvh::Interpose { inner: &interposed };
    show(&exe_name, image.bind_imports(&interposed, policy)?);
    if execute {
        let size = image.info().size_of_image as usize;
        // SAFETY: the image stays mapped, and nothing of it has run yet.
        unsafe { victory_loader::write_sites::apply_asked(&image_name, image.base(), size) };
    }
    // Direct 1:1 mouse camera (`VICTORY_MOUSE_CAMERA=direct`, opt-in): the look
    // hook is placed only when the build's prologue matches, before any title
    // thread runs; otherwise the mouse stays on the emulated right stick.
    #[cfg(windows)]
    if execute {
        // F9 performance overlay toggle callback (`victory-gpu::overlay::perf`).
        victory_hle::modules::gameinput::set_perf_overlay_toggle(
            victory_gpu::overlay::perf::toggle,
        );
        // Stall watchdog stack dumper (fires before the title's 30 s kill;
        // always available outside `diagnostics` builds too).
        victory_gpu::stall::stacks_with(victory_loader::dump_stacks);

        // SAFETY: the image stays mapped and no title thread runs yet.
        unsafe { victory_hle::mousehook::install(image.base()) };
        // SAFETY: as above; opt-in (`VICTORY_FIRST_PERSON=1`, F7 toggles).
        unsafe { victory_hle::firstperson::install(image.base()) };
        // SAFETY: as above; always tell `vehicle` the build 1.0.2.1 base so `fov`
        // and gameplay-state readers work even without keyboard driving enabled.
        if victory_game::identify(&hash).is_some() {
            unsafe { victory_hle::vehicle::know_image(image.base()) };
        }
        // SAFETY: as above; the vehicle controls check the build hash themselves.
        unsafe { victory_hle::vehicle::install(&hash, image.base()) };
        // Unconditional 4-view camera FOV hook on build 1.0.2.1 so live `live.toml`
        // edits from Default -> 80..=120 work mid-run without restart.
        // SAFETY: the image stays mapped and no title thread runs yet.
        unsafe {
            let _ = victory_hle::fov::install(image.base(), &hash);
        }
        // Unconditional zero-shader screen effects hook on build 1.0.2.1 (vignette,
        // film grain, lens flares): when installed, tell `shader_cache` so
        // `VICTORY_VIGNETTE=0` keeps 0% shader cache invalidation and live toggle.
        // SAFETY: the image stays mapped and no title thread runs yet.
        if unsafe { victory_hle::screenfx::install(image.base(), &hash) } {
            victory_gpu::shader_cache::set_vignette_hooked(true);
        }
        // Audio mixer no-output lock release (#930 / #211) and spatial audio
        // endpoint fallback (#3179 / #3794) on build 1.0.2.1.
        apply_audio_mix_unlock(&hash, image.base(), image.info().size_of_image as usize);
        install_spatial_audio_fallback(&hash, image.base());
        // SAFETY: as above; every map hook checks its prologue inside the image.
        unsafe { victory_hle::mapmouse::install(image.base()) };
        // SAFETY: as above; opt-in (`VICTORY_MENU_MOUSE=1`), checks all 9 FWUI prologues.
        unsafe {
            let _ = victory_hle::modules::gameinput::menumouse::install(&hash, image.base());
        }
        // Read-only minigame/radio right-stick context + opt-in native RAGE actions.
        victory_hle::native_actions::install_for(&hash, image.base());
        // Opt-in button prompts (`VICTORY_PROMPTS=auto|keys|playstation`);
        // unset / 0 / xbox leaves the icon movie untouched and installs no hook.
        prompts::install_from_env(&image, &hash);
        // Opt-in DualSense adaptive triggers, dynamic light bar, WASAPI haptics,
        // R2 vehicle notch, and PS5 single-strength rumble curve (build 1.0.2.1).
        install_dualsense(&hash, image.base(), image.info().size_of_image as usize);
        // Opt-in dynamic weather & seasonal schedule fixes (`VICTORY_WEATHER_FIX=1`).
        crate::weather::install(&hash, image.base());
        // Live `SettingsManager` driver (draw scale, title motion blur, live FPS cap).
        // SAFETY: the image stays mapped and no title thread runs yet.
        unsafe {
            let _ = victory_hle::settings::install(&hash, image.base());
        }
        // Live crowd & traffic population density hooks (`VICTORY_CROWD_DENSITY`,
        // `VICTORY_TRAFFIC_DENSITY`).
        #[cfg(target_arch = "x86_64")]
        // SAFETY: the image stays mapped and no title thread runs yet.
        unsafe {
            victory_hle::population::install(&hash, image.base());
        }
        // Rain collision height-range snapshot fix (fixes 1-frame ground-fog jumps).
        // SAFETY: the image stays mapped and no title thread runs yet.
        unsafe {
            let _ = victory_hle::rainrange::install(&hash, image.base());
        }
        // Remove the ~330 deg/s inter-frame camera turn clamp unless `VICTORY_TURN_LIMIT=1`.
        apply_turn_limit(&hash, image.base());
        // Optional aim/speed vignette removal (`VICTORY_AIM_VIGNETTE=0`).
        apply_aim_vignette(&hash, image.base());
        // Series S native TAAU fallback when host upscaler is off and user did not force `VICTORY_UPSCALER`.
        install_series_s_taau_fallback(&hash, image.base(), console, upscaler.is_some());
        // The launcher's live settings (`live.toml` beside us, `VICTORY_LIVE=0` off).
        victory_hle::live::start();
    }
    // The frame rate (VICTORY_FRAME_INTERVAL_MS, off without it): our frame
    // clock ticks at that interval (victory-gpu), and the title is given
    // the matching rate in place of its setting's 30 (VICTORY_TITLE_FPS
    // overrides it; `off` leaves the title alone). When `VICTORY_FRAME_RATE`
    // drives the cap live via `SettingsManager`, skip the static patches so
    // live `20/30/40/60` updates continue to take effect.
    #[cfg(windows)]
    if execute && let Some(ms) = victory_loader::frame_rate::asked_interval_ms() {
        if victory_hle::settings::live_frame_rate_requested() {
            println!(
                "frame rate: live SettingsManager cap active (VICTORY_FRAME_RATE); static title patches skipped"
            );
        } else {
            use victory_loader::frame_rate::{Patched, SITES, apply, title_interval_us, title_rate};
            let asked = std::env::var("VICTORY_TITLE_FPS").ok();
            match title_rate(ms, asked.as_deref()) {
                Some(rate) => {
                    let size = image.info().size_of_image as usize;
                    // SAFETY: the image stays mapped and nothing of it has run yet.
                    let done = unsafe { apply(image.base(), size, rate, &SITES) };
                    let patched = done.iter().filter(|d| **d == Patched::Done).count();
                    println!(
                        "frame rate: our clock {ms} ms; the title's rate {rate} ({patched} of {} reads of its setting patched; it asks for {} us at 60 Hz)",
                        SITES.len(),
                        title_interval_us(rate, false)
                    );
                }
                None => println!("frame rate: our clock {ms} ms; the title's own rate (30) left as it is"),
            }
        }
    }
    // The output size and render scale (VICTORY_OUTPUT, VICTORY_RENDER_SCALE,
    // VICTORY_UPSCALER; each off without it). If an unlisted ultrawide/16:10
    // `VICTORY_OUTPUT` already auto-engaged `victory-ultrawide`, clear it before
    // `resolution::apply_asked` so it does not warn about unlisted modes while
    // `VICTORY_RENDER_SCALE`/`VICTORY_UPSCALER` still apply.
    #[cfg(windows)]
    if execute {
        if uw_auto_preset
            && output_env
                .as_deref()
                .is_some_and(|spec| victory_loader::resolution::parse_output(spec).is_none())
        {
            // SAFETY: no title threads have been spawned yet.
            unsafe { std::env::remove_var("VICTORY_OUTPUT") };
        }
        let size = image.info().size_of_image as usize;
        // SAFETY: the image stays mapped and nothing of it has run yet.
        unsafe { victory_loader::resolution::apply_asked(image.base(), size) };
    }
    if !execute {
        println!("not executing (pass --execute to start the title)");
        return Ok(());
    }
    // Pre-window RAII display-sleep inhibit (`VICTORY_KEEP_AWAKE=0` opts out):
    // covers initial shader/pipeline startup before `CreateWindowExW` runs.
    let _sleep_guard = SleepInhibitGuard::acquire();
    // Release DualSense adaptive triggers, rumble motors, and USB PadHaptics
    // if `run` returns normally, errors out, or unwinds after startup.
    let _pad_release = PadReleaseGuard;
    victory_loader::report_crashes();
    if victory_loader::parachute_guard::enabled_by_env() {
        if victory_loader::enable_parachute_guard(&hash, image.base()) {
            tracing::info!("parachute mission guard enabled (VICTORY_PARACHUTE_GUARD=1)");
            println!("watchdog       parachute mission guard enabled (VICTORY_PARACHUTE_GUARD=1)");
        } else {
            tracing::warn!("parachute mission guard unavailable for this title image");
        }
    }
    victory_loader::log_crashes_to(temp.with_file_name("crashes.log"));
    victory_hle::modules::kernel::save_pipelines_on_console_close();
    install_pad_panic_shutdown();
    victory_hle::runtime::use_console_timers();
    #[cfg(feature = "diagnostics")]
    diagnostics(&image, &cfg);
    // Outside the diagnostics too: a title's hang watchdog fires while the
    // first world frames wait for their compute pipelines.
    poke(&hash[..16], image.base(), image.info().size_of_image as usize);
    let late = LateDlls {
        host: resolver.host.clone(),
        title_dir: title_dir.to_owned(),
        cache_dir: images,
        policy,
        mapped: std::sync::Mutex::new(dlls.clone()),
        lock: LoaderLock::default(),
    };
    victory_hle::runtime::set_title_dll_loader(Box::new(move |file| {
        late.load(file, show).map_err(|e| format!("{e:#}"))
    }));
    // Start ultrawide's borderless watcher only when requested and `VICTORY_DISPLAY` is unset.
    if let Some(opts) = uw_opts.as_ref()
        && opts.borderless != victory_ultrawide::Borderless::Off
        && std::env::var_os("VICTORY_DISPLAY").is_none_or(|v| v.is_empty())
    {
        victory_ultrawide::start_borderless_watcher(opts.borderless, opts.res);
    }
    // Start only after setup succeeds, immediately before title code can run.
    // The guard joins its worker before the mapped image is released.
    let _title_watchdog = quiet_title_watchdog(
        image.base(),
        &hash,
        std::env::var("VICTORY_TITLE_WATCHDOG").ok().as_deref(),
    );
    // Enable console MXCSR FTZ+DAZ and primary L3 CCD pinning before entering title execution.
    victory_hle::title_thread();
    // SAFETY: imports are bound; from here on we run title code.
    let main = unsafe { Arc::new(image).spawn_main(dlls)? };
    victory_hle::playtime::track(&main, temp.with_file_name("playtime.txt"));
    let code = main
        .join()
        .map_err(|_| anyhow::anyhow!("title main thread panicked"))??;
    victory_hle::modules::lifecycle::drain_saves();
    drop(_title_watchdog);
    println!("title exited with {code}");
    Ok(())
}

/// Prevents multiplicative FOV double-scaling when both `VICTORY_FOV_*`
/// (`victory_hle::fov`) and `uw-options.ini` `fov_scale` are configured.
/// Clears `opts.fov` and returns the dropped value when `hle_fov_chosen` is true.
#[cfg(any(windows, test))]
fn guard_ultrawide_fov(
    opts: &mut victory_ultrawide::Options,
    hle_fov_chosen: bool,
) -> Option<f64> {
    if hle_fov_chosen {
        opts.fov.take()
    } else {
        None
    }
}

/// Whether the title is in its mode without an audio output, as the last
/// [`audio_output_mode`] saw it.
#[cfg(windows)]
static AUDIO_NO_OUTPUT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(any(windows, test))]
fn should_report_audio_change(
    last: &std::sync::atomic::AtomicBool,
    no_output: bool,
    ending: bool,
) -> bool {
    let was = last.swap(no_output, std::sync::atomic::Ordering::Relaxed);
    was != no_output && !ending
}

/// Entered at `aud_engine_set_no_output_q(engine, on)`: logs when the title
/// gives up on an audio output and when it regains one.
#[cfg(windows)]
unsafe extern "C" fn audio_output_mode(regs: *mut victory_loader::callhook::Regs) {
    // SAFETY: the thunk passes its saved registers.
    let on = unsafe { (*regs).rdx } & 0xFF != 0;
    if !should_report_audio_change(
        &AUDIO_NO_OUTPUT,
        on,
        victory_hle::modules::lifecycle::title_ending(),
    ) {
        return;
    }
    if on {
        tracing::warn!(
            "audio: the title found no audio output it could use and runs without sound \
             (it may stay silent until the playback device changes or the game restarts)"
        );
    } else {
        tracing::info!("audio: the title has an output again");
    }
}

/// Points the early return of the title's audio mix (taken when it has no
/// output stream) at the function's unlocking exit so the stream manager's
/// lock is released instead of deadlocking (#930 / #211; ported from
/// `larp-main/apps/larp/src/hooks.rs`, GPL-3.0-or-later).
#[cfg(windows)]
fn apply_audio_mix_unlock(hash: &str, base: usize, size: usize) {
    let Some(p) = victory_game::hooks::hooks(hash).and_then(|h| h.audio_mix_unlock.as_ref()) else {
        tracing::debug!("hook: none for this build (audio mix lock)");
        return;
    };
    let f = &p.no_output;
    if f.rva.checked_add(f.entry.len()).is_some_and(|end| end <= size) {
        // SAFETY: exact build hash verified, image mapped at `base`, prologue
        // checked by `hook_entry`, and no title thread runs yet.
        if let Err(e) =
            unsafe { victory_loader::callhook::hook_entry(base + f.rva, f.entry, audio_output_mode) }
        {
            tracing::warn!("hook: audio output mode not watched: {e}");
        }
    }
    if p.rva.checked_add(p.bytes.len()).is_none_or(|end| end > size)
        || p.tail.checked_add(p.tail_bytes.len()).is_none_or(|end| end > size)
    {
        tracing::warn!(
            "hook: audio mix lock out of image bounds (rva={:#x}, tail={:#x}, size={:#x})",
            p.rva,
            p.tail,
            size
        );
        return;
    }
    // SAFETY: exact build hash matched, `tail..tail+tail_bytes.len()` checked
    // inside mapped image `base..base+size`, and no title thread runs yet.
    let tail =
        unsafe { std::slice::from_raw_parts((base + p.tail) as *const u8, p.tail_bytes.len()) };
    if tail != p.tail_bytes {
        tracing::warn!(
            "hook: audio mix lock not patched: the unlocking exit at title+{:#x} is {tail:02x?}, expected {:02x?}",
            p.tail,
            p.tail_bytes
        );
        return;
    }
    let Some(new) = p.patched() else {
        tracing::warn!(
            "hook: audio mix lock not patched: the unlocking exit is out of a jump's reach"
        );
        return;
    };
    // SAFETY: both `bytes` (checked inside `patch`) and `tail_bytes` (checked
    // above) match the verified build 1.0.2.1 image, and no title thread runs
    // yet. `victory_loader::patch` handles `VirtualProtect` + `FlushInstructionCache`.
    match unsafe { victory_loader::patch(base + p.rva, &p.bytes, &new) } {
        Ok(()) => tracing::info!(
            "hook: audio mix unlocks when it has no output (title+{:#x} -> title+{:#x})",
            p.rva,
            p.tail
        ),
        Err(e) => tracing::warn!(
            "hook: audio mix lock at title+{:#x} not patched: {e}",
            p.rva
        ),
    }
}

/// Detours the title's spatial audio endpoint initializer on build 1.0.2.1 to
/// diagnose COM failures and fall back to stereo or an active physical render
/// endpoint (#3179 / #3794; ported from `vodka-main` / `larp-main`,
/// GPL-3.0-or-later).
#[cfg(windows)]
fn install_spatial_audio_fallback(hash: &str, base: usize) {
    let Some(spec) = victory_game::hooks::hooks(hash).and_then(|h| h.spatial_audio_init.as_ref())
    else {
        tracing::debug!("hook: none for this build (spatial audio fallback)");
        return;
    };
    // SAFETY: exact build hash verified for Series X 1.0.2.1, mapped at `base`,
    // and no title thread runs yet.
    match unsafe { victory_hle::spatial_fallback::install_default(base) } {
        Ok(()) => tracing::info!(
            "hook: spatial audio initializer at title+{:#x} hooked for COM diagnostics and endpoint fallback",
            spec.init.rva
        ),
        Err(e) => tracing::warn!(
            "hook: spatial audio initializer at title+{:#x} not hooked: {e}",
            spec.init.rva
        ),
    }
}

/// Wires DualSense loader callbacks into `victory-hle` and installs the opt-in
/// DualSense adaptive-trigger, dynamic light bar, WASAPI haptics, R2 vehicle
/// notch, and PS5 single-strength rumble hooks (build 1.0.2.1 only).
#[cfg(windows)]
fn install_dualsense(hash: &str, base: usize, size: usize) {
    victory_hle::modules::gameinput::register_dualsense_loader_hooks(
        victory_hle::modules::gameinput::DualSenseLoaderHooks {
            set_ps5_rumble_active: Some(victory_loader::ps5_rumble::set_active),
            set_vehicle_notch_active: Some(victory_loader::vehicle_notch::set_active),
            set_vehicle_notch_pad: Some(victory_loader::vehicle_notch::set_pad),
        },
    );
    // SAFETY: `base` is the mapped title image of `size` bytes and no title
    // thread runs yet; each hook guards on build 1.0.2.1 and target bytes.
    unsafe {
        victory_hle::modules::gameinput::install_dualsense_hooks(hash, base, size);
        if victory_hle::modules::gameinput::dualsense_triggers_hooks_enabled()
            && hash.starts_with("b99f876b74d4a77f")
        {
            let active = victory_hle::modules::gameinput::ps5_rumble_active();
            let log = victory_hle::modules::gameinput::pad_effects_log_enabled();
            let _ = victory_loader::vehicle_notch::install(base, size, log, active);
            let _ = victory_loader::ps5_rumble::install(base, size, active);
        }
    }
}

/// Whether display/system sleep inhibition is active (`VICTORY_KEEP_AWAKE=0` opts out).
#[cfg(any(windows, test))]
fn keep_awake_enabled(value: Option<&str>) -> bool {
    value.is_none_or(|v| v.trim() != "0")
}

/// Pre-window RAII display-sleep inhibit guard (`V4.4c`, ported from VODKA
/// `apps/larp/src/run.rs`, GPL-3.0-or-later): keeps Windows from blanking the
/// display or suspending during initial shader compilation before
/// `CreateWindowExW` runs, resetting `ES_CONTINUOUS` on drop.
#[cfg(windows)]
struct SleepInhibitGuard {
    armed: bool,
}

#[cfg(windows)]
impl SleepInhibitGuard {
    const ES_CONTINUOUS: u32 = 0x8000_0000;
    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
    const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;

    fn acquire() -> Self {
        let env = std::env::var("VICTORY_KEEP_AWAKE").ok();
        if !keep_awake_enabled(env.as_deref()) {
            return Self { armed: false };
        }
        unsafe extern "system" {
            fn SetThreadExecutionState(es_flags: u32) -> u32;
        }
        // SAFETY: Win32 kernel32 power-state request on the calling thread.
        unsafe {
            SetThreadExecutionState(
                Self::ES_CONTINUOUS | Self::ES_SYSTEM_REQUIRED | Self::ES_DISPLAY_REQUIRED,
            );
        }
        Self { armed: true }
    }
}

#[cfg(windows)]
impl Drop for SleepInhibitGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        unsafe extern "system" {
            fn SetThreadExecutionState(es_flags: u32) -> u32;
        }
        // SAFETY: clears this thread's execution-state request on exit.
        unsafe {
            SetThreadExecutionState(Self::ES_CONTINUOUS);
        }
    }
}

/// Whether `VICTORY_TURN_LIMIT=1` asks to leave the console camera turn-rate clamp in place.
#[cfg(any(windows, test))]
fn turn_limit_kept(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim() == "1")
}

/// Removes the console's ~330 deg/s inter-frame camera turn clamp (`0x87_52D4`,
/// `ja +0x326` -> 6x NOP) unless `VICTORY_TURN_LIMIT=1`, so fast mouse turns
/// emit accurate motion vectors for TAA/DLSS/FSR/FG (`V5.1c`, ported from
/// VODKA / SAS CNF LARP LAUNCHER 1.4.2 / LarpCity #3362, GPL-3.0-or-later).
#[cfg(windows)]
fn apply_turn_limit(hash: &str, base: usize) {
    let env = std::env::var("VICTORY_TURN_LIMIT").ok();
    if turn_limit_kept(env.as_deref()) {
        tracing::info!(
            "hook: camera turn-rate clamp left in place (VICTORY_TURN_LIMIT=1)"
        );
        return;
    }
    let Some(l) = victory_game::identify(hash).and_then(|b| b.turn_limit) else {
        tracing::debug!("hook: none for this build (turn limit)");
        return;
    };
    // SAFETY: build hash verified, image mapped at `base`, bytes pre-checked
    // by `victory_loader::patch`, and no title thread runs yet.
    match unsafe { victory_loader::patch(base + l.rva, l.old, l.new) } {
        Ok(()) => tracing::info!(
            "hook: motion vectors follow the camera through fast turns (title+{:#x})",
            l.rva
        ),
        Err(e) => tracing::warn!(
            "hook: turn limit at title+{:#x} not patched: {e}",
            l.rva
        ),
    }
}

/// Whether `VICTORY_AIM_VIGNETTE` asks to strip the aiming/high-speed vignette
/// (`0`, `off`, `false`, `no`). Default (unset / `1` / `on`) keeps it.
#[cfg(any(windows, test))]
fn aim_vignette_disabled(value: Option<&str>) -> bool {
    let Some(trimmed) = value.map(str::trim) else {
        return false;
    };
    trimmed.eq_ignore_ascii_case("0")
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("no")
}

/// Strips `SPOTMETER_aiming` and `SPOTMETER_fast` dark vignette blocks when
/// `VICTORY_AIM_VIGNETTE=0` (`V3.4`, ported from VODKA / Darner `vi_patch`,
/// GPL-3.0-or-later): verifies both 9/12-byte guard signatures before patching
/// each `jne rel8` (`0x75`) to `jmp rel8` (`0xEB`), rolling back the first
/// site if the second fails.
#[cfg(windows)]
fn apply_aim_vignette(hash: &str, base: usize) {
    let env = std::env::var("VICTORY_AIM_VIGNETTE").ok();
    if !aim_vignette_disabled(env.as_deref()) {
        return;
    }
    let Some(p) = victory_game::hooks::hooks(hash).and_then(|h| h.spotmeter) else {
        tracing::warn!(
            "hook: none for this build (aim_vignette): VICTORY_AIM_VIGNETTE=0 does nothing"
        );
        return;
    };
    for (rva, bytes) in p.guards {
        // SAFETY: exact build hash matched, mapped at `base`, no title threads running.
        let found = unsafe { std::slice::from_raw_parts((base + rva) as *const u8, bytes.len()) };
        if found != bytes {
            tracing::warn!(
                "hook: aim_vignette not applied: title+{rva:#x} is {found:02x?}, expected {bytes:02x?}"
            );
            return;
        }
    }
    let [aim, fast] = p.jumps();
    let [(_, a), (_, f)] = p.guards;
    let jne = |g: &[u8]| [g[g.len() - 2], g[g.len() - 1]];
    let jmp = |g: &[u8]| [0xEB, g[g.len() - 1]];
    // SAFETY: both guard signatures verified above before any title thread runs;
    // second patch failure restores the first byte-for-byte.
    let done = unsafe {
        victory_loader::patch(base + aim, &jne(a), &jmp(a)).and_then(|()| {
            victory_loader::patch(base + fast, &jne(f), &jmp(f)).inspect_err(|_| {
                let _ = victory_loader::patch(base + aim, &jmp(a), &jne(a));
            })
        })
    };
    match done {
        Ok(()) => tracing::info!(
            "hook: aim and speed vignette stripped (VICTORY_AIM_VIGNETTE=0): jne -> jmp at title+{aim:#x} and title+{fast:#x}"
        ),
        Err(e) => tracing::warn!("hook: aim_vignette not applied: {e}"),
    }
}

/// Whether the Series S native TAAU fallback (`frame_upscaler_pick_mode` 7 -> 6)
/// should be installed: only on Series S, when host DLSS/FSR upscaling is off
/// and the user has not explicitly forced `VICTORY_UPSCALER`.
#[cfg(any(windows, test))]
fn series_s_taau_fallback_needed(
    console: Console,
    host_upscaler_active: bool,
    user_upscaler_env: Option<&str>,
) -> bool {
    matches!(console, Console::SeriesS)
        && !host_upscaler_active
        && user_upscaler_env.is_none_or(|v| v.trim().is_empty())
}

#[cfg(windows)]
static SERIES_S_PICK_MODE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(windows)]
extern "system" fn series_s_taau_fallback() -> u32 {
    // SAFETY: populated by `victory_loader::detour` before any title thread starts.
    let original: extern "system" fn() -> u32 = unsafe {
        std::mem::transmute(SERIES_S_PICK_MODE.load(std::sync::atomic::Ordering::Acquire))
    };
    let picked = original();
    if picked == 7 { 6 } else { picked }
}

/// Detours `frame_upscaler_pick_mode` on Series S when host upscaling is off
/// and `VICTORY_UPSCALER` was not explicitly forced, falling back from mode `7`
/// (Xbox FSR4 ACO, which hardcodes 1080p tables and divides by zero at other
/// output sizes) to mode `6` (title native TAAU) (`V2.4`, ported from VODKA
/// `apps/larp/src/hooks.rs`, GPL-3.0-or-later).
#[cfg(windows)]
fn install_series_s_taau_fallback(
    hash: &str,
    base: usize,
    console: Console,
    host_upscaler_active: bool,
) {
    let user_upscaler = std::env::var("VICTORY_UPSCALER").ok();
    if !series_s_taau_fallback_needed(console, host_upscaler_active, user_upscaler.as_deref()) {
        return;
    }
    let Some(mode) = victory_game::hooks::hooks(hash).and_then(|h| h.upscaler_pick_mode) else {
        tracing::debug!("upscaler: no upscaler_pick_mode hook for this build");
        return;
    };
    let f = &mode.pick;
    // SAFETY: exact build hash matched, mapped at `base`, prologue + RIP-relative
    // offset verified by `victory_loader::detour`, and no title thread runs yet.
    match unsafe {
        victory_loader::detour(
            base + f.rva,
            f.entry,
            f.rip_relative,
            series_s_taau_fallback as *const () as usize,
            &SERIES_S_PICK_MODE,
        )
    } {
        Ok(()) => {
            tracing::info!(
                "hook: frame_upscaler_pick_mode at title+{:#x} (Series S FSR4 -> native TAAU fallback)",
                f.rva
            );
            println!("upscaling      Series S FSR4 -> native TAAU fallback hooked");
        }
        Err(e) => tracing::warn!(
            "upscaler: frame_upscaler_pick_mode at title+{:#x} not placed: {e}",
            f.rva
        ),
    }
}

/// Releases DualSense adaptive triggers, rumble motors, and USB PadHaptics on
/// drop (normal exit, error return, or panic unwind from `run`).
#[cfg(windows)]
struct PadReleaseGuard;

#[cfg(windows)]
impl Drop for PadReleaseGuard {
    fn drop(&mut self) {
        victory_hle::modules::gameinput::shutdown();
    }
}

/// Chains `gameinput::shutdown()` ahead of the active panic hook so a panic
/// on any thread releases DualSense triggers and rumble motors before exit.
#[cfg(windows)]
fn install_pad_panic_shutdown() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            victory_hle::modules::gameinput::shutdown();
            prev(info);
        }));
    });
}

/// The debugging aids (README): scheduled stack dumps, watched values and
/// memory saved on a crash.
#[cfg(all(windows, feature = "diagnostics"))]
fn diagnostics(image: &victory_loader::LoadedImage, cfg: &victory_core::Config) {
    victory_loader::dump_stacks_on_schedule();
    victory_loader::profile_on_schedule(victory_hle::frame_phase);
    victory_hle::modules::audio::capture::start();
    watch(image.base(), image.info().size_of_image as usize);
    timers(image.base(), image.info().size_of_image as usize);
    // Debugging aid: `VICTORY_CRASH_SAVE=<rva>:<len>,...` (hex) writes those
    // title ranges to `crash-<rva>.bin` in the cache dir on a crash.
    let size = image.info().size_of_image as usize;
    let ranges = std::env::var("VICTORY_CRASH_SAVE").unwrap_or_default();
    let hex = |s: &str| usize::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok();
    victory_loader::save_on_crash(
        ranges
            .split(',')
            .filter_map(|r| r.split_once(':'))
            .filter_map(|(rva, len)| Some((hex(rva)?, hex(len)?)))
            .filter(|&(rva, len)| rva.checked_add(len).is_some_and(|end| end <= size))
            .map(|(rva, len)| {
                let file = cfg.cache_dir.join(format!("crash-{rva:x}.bin"));
                (image.base() + rva, len, file)
            })
            .collect(),
    );
}

/// Debugging aid: `VICTORY_WATCH=<rva>,...` (hex) logs the u32 at each
/// title+rva whenever it changes, polled every 5 ms (an engine's state, say).
#[cfg(all(windows, feature = "diagnostics"))]
fn watch(base: usize, size: usize) {
    let Ok(list) = std::env::var("VICTORY_WATCH") else {
        return;
    };
    let rvas: Vec<usize> = list
        .split(',')
        .filter_map(|r| usize::from_str_radix(r.trim().trim_start_matches("0x"), 16).ok())
        .filter(|&rva| rva + 4 <= size)
        .collect();
    std::thread::spawn(move || {
        let mut seen = vec![None; rvas.len()];
        loop {
            for (&rva, seen) in rvas.iter().zip(&mut seen) {
                // SAFETY: four bytes inside the mapped image, checked above.
                let value = unsafe { ((base + rva) as *const u32).read_volatile() };
                if *seen != Some(value) {
                    eprintln!("VIctory: title+{rva:#x} = {value:#x}");
                    *seen = Some(value);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    });
}

/// Debugging aid: `VICTORY_TIMER_LOG=1` logs the title's timers once a
/// second (`victory_loader::frame_rate`): its frame time and limiter flag,
/// and each timer's two times, step in seconds and in milliseconds. Whether
/// game time keeps to the wall clock at any frame rate is read from these.
#[cfg(all(windows, feature = "diagnostics"))]
fn timers(base: usize, size: usize) {
    use victory_loader::frame_rate::{FRAME_US, LIMITER_ON, TIMERS};
    if std::env::var("VICTORY_TIMER_LOG").ok().as_deref() != Some("1") {
        return;
    }
    if TIMERS.iter().chain([&FRAME_US, &LIMITER_ON]).any(|&rva| rva + 0x14 > size) {
        return;
    }
    std::thread::spawn(move || {
        let start = std::time::Instant::now();
        let u32_at = |rva: usize| {
            // SAFETY: inside the mapped image (checked above), title data.
            unsafe { ((base + rva) as *const u32).read_volatile() }
        };
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let timers: Vec<String> = TIMERS
                .iter()
                .map(|&t| {
                    let step = f32::from_bits(u32_at(t + 0xc));
                    format!("{} {} {step:.4} {}", u32_at(t), u32_at(t + 4), u32_at(t + 0x10))
                })
                .collect();
            eprintln!(
                "VIctory: the title's timers at {} ms: frame_us {} limiter {} frames {}; timers (time ms, frames, step s, step ms): {}",
                start.elapsed().as_millis(),
                u32_at(FRAME_US),
                u32_at(LIMITER_ON) & 0xff,
                victory_hle::frames_begun(),
                timers.join(" | ")
            );
        }
    });
}

/// Debugging aid: `VICTORY_POKE=[<hash>@]<rva>:<byte>,...` (hex) writes the byte at
/// each title+rva twice a second. A title that ends itself when its main
/// loop has not ticked for a while (Grand Theft Auto VI: 30 s) runs on
/// through slower frames with its tick flag poked. The address must be
/// writable title data. Grand Theft Auto VI's watchdog (title+0x2215a60)
/// starts its count again on every pass while title+0x71b6330 has bit 0 set.
/// An entry `<hash>@<rva>:<byte>` is only for the title build whose image
/// hash starts with `<hash>`. `VICTORY_POKE=off`: nothing.
#[cfg(windows)]
fn poke(title: &str, base: usize, size: usize) {
    let Ok(list) = std::env::var("VICTORY_POKE") else {
        return;
    };
    let pokes = pokes_for(&list, title, size);
    if pokes.is_empty() {
        if !list.trim().eq_ignore_ascii_case("off") {
            eprintln!("VICTORY_POKE: nothing for title build {title} ({list}), nothing written");
        }
        return;
    }
    println!("poke           {title}: {pokes:x?}");
    std::thread::spawn(move || {
        loop {
            for &(rva, byte) in &pokes {
                // SAFETY: a byte inside the mapped image, checked above.
                unsafe { ((base + rva) as *mut u8).write_volatile(byte) };
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    });
}

/// The `(rva, byte)` writes `VICTORY_POKE`'s `list` asks of the title whose image hash is
/// `title`, inside an image of `size` bytes.
#[cfg(any(windows, test))]
fn pokes_for(list: &str, title: &str, size: usize) -> Vec<(usize, u8)> {
    let hex = |s: &str| usize::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok();
    list.split(',')
        .filter_map(|entry| match entry.split_once('@') {
            Some((build, rest)) => {
                let build = build.trim();
                (!build.is_empty() && title.starts_with(&build.to_ascii_lowercase())).then_some(rest)
            }
            None => Some(entry),
        })
        .filter_map(|p| p.split_once(':'))
        .filter_map(|(rva, byte)| Some((hex(rva)?, u8::try_from(hex(byte)?).ok()?)))
        .filter(|&(rva, _)| rva < size)
        .collect()
}

/// `VICTORY_TITLE_WATCHDOG=0`: the title's watchdog is told to quit. It ends
/// the process when its heartbeat has not changed for 30 one-second ticks,
/// by writing to address 0 (`+0x23cf683`, which reads as a crash); a stall
/// the frame loop does not cause (stream-in, a long driver call) still trips
/// it. The quit flag is set again every half second, as the title may clear
/// it while it starts. Off by default: with it a real hang stays a hang
/// instead of ending. `VICTORY_STACKS_AT_KILL=1` names where every thread
/// stands when the kill comes anyway.
#[cfg(windows)]
struct QuietTitleWatchdog {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
impl Drop for QuietTitleWatchdog {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(worker) = self.worker.take() {
            // Wake the worker immediately; joining guarantees it can no longer
            // touch the mapped image when run returns and drops it.
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

/// Sets the quit flag again every half second until stopped: the title may
/// clear it while it starts.
#[cfg(windows)]
fn keep_quitting(flag: &std::sync::atomic::AtomicU8, stop: &std::sync::atomic::AtomicBool) {
    while !stop.load(std::sync::atomic::Ordering::Acquire) {
        flag.fetch_or(1, std::sync::atomic::Ordering::SeqCst);
        std::thread::park_timeout(std::time::Duration::from_millis(500));
    }
}

/// The guard that keeps the title's watchdog quit flag set, when
/// `VICTORY_TITLE_WATCHDOG` is `0` and the build is the one the flag was
/// found in; `None` (nothing done) otherwise.
#[cfg(windows)]
fn quiet_title_watchdog(base: usize, hash: &str, asked: Option<&str>) -> Option<QuietTitleWatchdog> {
    if !asked.is_some_and(|v| v.trim() == "0") {
        return None;
    }
    let Some(flag) = victory_loader::watchdog_quit_flag(base, hash) else {
        eprintln!(
            "VICTORY_TITLE_WATCHDOG=0: the title's watchdog is not where it is in 1.0.2.1; left alone"
        );
        return None;
    };
    println!("watchdog       the title's 30 s watchdog is told to quit (VICTORY_TITLE_WATCHDOG=0)");
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker_stop = std::sync::Arc::clone(&stop);
    let worker = std::thread::Builder::new()
        .name("victory-watchdog-off".to_owned())
        .spawn(move || {
            // SAFETY: the guard joins this worker before the mapped image is
            // dropped, so this writable byte remains valid for the worker's life.
            let byte = unsafe { &*(flag as *const std::sync::atomic::AtomicU8) };
            keep_quitting(byte, &worker_stop);
        });
    match worker {
        Ok(worker) => Some(QuietTitleWatchdog {
            stop,
            worker: Some(worker),
        }),
        Err(error) => {
            eprintln!(
                "VICTORY_TITLE_WATCHDOG=0: the title's watchdog could not be told to quit: {error}"
            );
            None
        }
    }
}

/// DLLs the host or our runtime provide are never taken from the title.
#[cfg(windows)]
fn title_dll(host: &victory_hle::HostPolicy, dll: &str) -> bool {
    !host.allows(dll) && !victory_hle::registry().iter().any(|m| m.serves(dll))
}

/// The DLLs among `imported` (the main image's static imports) that must
/// come from the title's folder (`wanted`) but were not mapped from it:
/// none of their imports can be bound. Each named once, case ignored.
#[cfg(any(windows, test))]
fn absent_title_dlls(
    imported: &[&str],
    mapped: &[&str],
    wanted: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    let mut absent: Vec<String> = Vec::new();
    for &dll in imported {
        let known = |list: &[&str]| list.iter().any(|m| m.eq_ignore_ascii_case(dll));
        if wanted(dll) && !known(mapped) && !absent.iter().any(|a| a.eq_ignore_ascii_case(dll)) {
            absent.push(dll.to_owned());
        }
    }
    absent
}

/// Title DLLs the title loads itself (`LoadLibrary`) that nothing imports,
/// e.g. The title's upscaler behind its FidelityFX loader.
#[cfg(windows)]
struct LateDlls {
    host: victory_hle::HostPolicy,
    title_dir: std::path::PathBuf,
    cache_dir: std::path::PathBuf,
    policy: victory_loader::UnimplementedPolicy,
    /// Every title DLL mapped so far, to bind new ones against.
    mapped: std::sync::Mutex<Vec<(String, victory_loader::LoadedImage)>>,
    lock: LoaderLock,
}

#[cfg(windows)]
impl LateDlls {
    /// Every `LoadLibrary` of the title comes here first. Returns a title
    /// image called `file`, mapping it and the title DLLs it needs first,
    /// binding them and running their `DllMain` on the calling thread, as
    /// the Windows loader would; `None` if `file` is no title image.
    fn load(
        &self,
        file: &str,
        show: impl Fn(&str, victory_loader::BindReport),
    ) -> Result<Option<usize>> {
        use victory_hle::runtime::{forget_image, image_named, set_image_path};
        // Waits while another thread initialises a DLL; a `DllMain` that
        // loads another DLL re-enters.
        self.lock.hold(|| {
            if let Some(base) = image_named(file) {
                return Ok(Some(base));
            }
            let new = {
                let mut mapped = self.mapped.lock().unwrap_or_else(|e| e.into_inner());
                let wanted = |dll: &str| title_dll(&self.host, dll) && image_named(dll).is_none();
                let new = victory_loader::load_title_dll(
                    file,
                    &self.title_dir,
                    &self.cache_dir,
                    &wanted,
                )?;
                let hle = victory_hle::HleResolver::new(self.host.clone());
                let old = victory_loader::WithTitleDlls {
                    inner: &hle,
                    dlls: &mapped,
                };
                let resolver = victory_loader::WithTitleDlls {
                    inner: &old,
                    dlls: &new,
                };
                // Late-loaded Bink DLLs are skipped too (`VICTORY_SKIP_BINK`).
                let resolver = victory_hle::modules::bink::SkipMovies { inner: &resolver };
                for (name, dll) in &new {
                    println!(
                        "title dll      {name} at {:#x} (loaded by the title)",
                        dll.base()
                    );
                    show(name, dll.bind_imports(&resolver, self.policy)?);
                    set_image_path(dll.base(), &self.title_dir.join(name));
                }
                // Visible before their `DllMain`s run, which may load more.
                mapped.extend(new.iter().cloned());
                new
            };
            let failed = new.iter().enumerate().find_map(|(i, (name, dll))| {
                // SAFETY: bound above, dependencies attached first.
                let attached = unsafe { dll.attach() };
                attached
                    .err()
                    .map(|e| (i, e.context(format!("attaching {name}"))))
            });
            let Some((i, error)) = failed else {
                return Ok(new.last().map(|(_, dll)| dll.base()));
            };
            // As `LoadLibrary` does when a `DllMain` fails: detach what this
            // load attached (the failed one too) and unmap all of it.
            let bases: Vec<_> = new.iter().map(|(_, d)| d.base()).collect();
            self.mapped
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(_, d)| !bases.contains(&d.base()));
            for (_, done) in new[..=i].iter().rev() {
                // SAFETY: attached (or failing to) on this thread just now.
                unsafe { done.detach() };
            }
            for (_, dll) in new {
                forget_image(dll.base());
                // SAFETY: detached, and no title code holds it yet.
                unsafe { dll.unload() };
            }
            Err(error)
        })
    }
}

/// The Windows loader lock's shape: one thread at a time, re-entered by
/// the thread that holds it.
#[cfg(windows)]
#[derive(Default)]
struct LoaderLock {
    owner: std::sync::Mutex<(Option<std::thread::ThreadId>, usize)>,
    free: std::sync::Condvar,
}

#[cfg(windows)]
impl LoaderLock {
    fn hold<T>(&self, f: impl FnOnce() -> T) -> T {
        let me = std::thread::current().id();
        let lock = || self.owner.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut owner = lock();
            while owner.0.is_some_and(|o| o != me) {
                owner = self.free.wait(owner).unwrap_or_else(|e| e.into_inner());
            }
            *owner = (Some(me), owner.1 + 1);
        }
        let result = f();
        let mut owner = lock();
        owner.1 -= 1;
        if owner.1 == 0 {
            owner.0 = None;
            self.free.notify_one();
        }
        result
    }
}

#[cfg(test)]
mod absent_tests {
    use super::absent_title_dlls;

    #[test]
    fn title_dlls_missing_from_the_folder_are_named_once() {
        // The host provides kernel32, our runtime d3d12_xs; the rest are the
        // title's own (#930: the four DLLs beside the executable missing).
        let wanted = |dll: &str| {
            !["KERNEL32.dll", "d3d12_xs.dll"]
                .iter()
                .any(|h| h.eq_ignore_ascii_case(dll))
        };
        let imported = [
            "KERNEL32.dll",
            "d3d12_xs.dll",
            "XboxBvhBuilder.dll",
            "MSVCP140.dll",
            "Bink2Scarlett.dll",
            "xboxbvhbuilder.dll",
        ];
        let mapped = ["msvcp140.dll"];
        assert_eq!(
            absent_title_dlls(&imported, &mapped, &wanted),
            ["XboxBvhBuilder.dll", "Bink2Scarlett.dll"]
        );
    }

    #[test]
    fn a_complete_package_has_nothing_absent() {
        let wanted = |dll: &str| dll.starts_with("Title");
        assert!(absent_title_dlls(&["Title.dll", "Host.dll"], &["TITLE.DLL"], &wanted).is_empty());
        assert!(absent_title_dlls(&[], &[], &wanted).is_empty());
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::sync::{Arc, Mutex};

    #[test]
    fn loader_lock_is_reentrant_and_exclusive() {
        let lock = Arc::new(super::LoaderLock::default());
        assert_eq!(lock.hold(|| lock.hold(|| 7)), 7);
        let order = Arc::new(Mutex::new(Vec::new()));
        let other = lock.hold(|| {
            let (theirs, their_order) = (lock.clone(), order.clone());
            let other = std::thread::spawn(move || {
                theirs.hold(|| their_order.lock().unwrap().push(2));
            });
            std::thread::sleep(std::time::Duration::from_millis(50));
            order.lock().unwrap().push(1);
            other
        });
        other.join().unwrap();
        assert_eq!(*order.lock().unwrap(), [1, 2]);
    }

    #[test]
    fn cpu_feature_check_matches_host() {
        let skip = std::env::var(super::SKIP_CPU_CHECK_ENV).ok();
        #[cfg(target_arch = "x86_64")]
        let expected_ok =
            std::arch::is_x86_feature_detected!("avx2") || skip.as_deref() == Some("1");
        #[cfg(not(target_arch = "x86_64"))]
        let expected_ok = true;
        assert_eq!(super::check_cpu_features().is_ok(), expected_ok);
    }
}

#[cfg(test)]
mod cpu_check_tests {
    use super::{SKIP_CPU_CHECK_ENV, check_cpu_features_with};

    #[test]
    fn avx2_present_passes() {
        assert!(check_cpu_features_with(true, None).is_ok());
        assert!(check_cpu_features_with(true, Some("0")).is_ok());
        assert!(check_cpu_features_with(true, Some("1")).is_ok());
    }

    #[test]
    fn avx2_missing_fails_with_clear_error() {
        for skip in [None, Some(""), Some("0"), Some("true")] {
            let err = check_cpu_features_with(false, skip).unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("AVX2"), "unexpected error: {msg}");
            assert!(msg.contains("Xbox Series"), "unexpected error: {msg}");
            assert!(msg.contains(SKIP_CPU_CHECK_ENV), "unexpected error: {msg}");
        }
    }

    #[test]
    fn skip_env_var_bypasses_missing_avx2() {
        assert!(check_cpu_features_with(false, Some("1")).is_ok());
    }
}

#[cfg(test)]
mod runtime_hook_switch_tests {
    use crate::Console;

    use super::{
        aim_vignette_disabled, guard_ultrawide_fov, keep_awake_enabled,
        series_s_taau_fallback_needed, should_report_audio_change, turn_limit_kept,
    };

    #[test]
    fn ultrawide_fov_is_cleared_when_hle_fov_is_chosen() {
        let mut opts = victory_ultrawide::Options {
            fov: Some(1.2),
            ..Default::default()
        };
        assert_eq!(guard_ultrawide_fov(&mut opts, false), None);
        assert_eq!(opts.fov, Some(1.2));

        assert_eq!(guard_ultrawide_fov(&mut opts, true), Some(1.2));
        assert_eq!(opts.fov, None);
    }

    #[test]
    fn audio_no_output_reports_only_transitions_while_not_ending() {
        let last = std::sync::atomic::AtomicBool::new(false);
        assert!(!should_report_audio_change(&last, false, false));
        assert!(should_report_audio_change(&last, true, false));
        assert!(!should_report_audio_change(&last, true, false));
        // Transitions during title shutdown stay quiet.
        assert!(!should_report_audio_change(&last, false, true));
        assert!(should_report_audio_change(&last, true, false));
    }

    #[test]
    fn keep_awake_is_on_by_default_and_opts_out_with_zero() {
        assert!(keep_awake_enabled(None));
        assert!(keep_awake_enabled(Some("")));
        assert!(keep_awake_enabled(Some("1")));
        assert!(!keep_awake_enabled(Some("0")));
        assert!(!keep_awake_enabled(Some(" 0 ")));
    }

    #[test]
    fn turn_limit_removal_is_on_by_default_and_opts_out_with_one() {
        assert!(!turn_limit_kept(None));
        assert!(!turn_limit_kept(Some("0")));
        assert!(turn_limit_kept(Some("1")));
        assert!(turn_limit_kept(Some(" 1 ")));
    }

    #[test]
    fn aim_vignette_strip_triggers_only_on_explicit_disable() {
        assert!(!aim_vignette_disabled(None));
        assert!(!aim_vignette_disabled(Some("")));
        assert!(!aim_vignette_disabled(Some("1")));
        assert!(!aim_vignette_disabled(Some("on")));
        assert!(aim_vignette_disabled(Some("0")));
        assert!(aim_vignette_disabled(Some(" 0 ")));
        assert!(aim_vignette_disabled(Some("off")));
        assert!(aim_vignette_disabled(Some("FALSE")));
        assert!(aim_vignette_disabled(Some("no")));
    }

    #[test]
    fn series_s_taau_fallback_only_runs_on_series_s_without_upscaler_or_override() {
        assert!(series_s_taau_fallback_needed(Console::SeriesS, false, None));
        assert!(series_s_taau_fallback_needed(
            Console::SeriesS,
            false,
            Some("  ")
        ));
        assert!(!series_s_taau_fallback_needed(
            Console::SeriesS,
            true,
            None
        ));
        assert!(!series_s_taau_fallback_needed(
            Console::SeriesS,
            false,
            Some("7")
        ));
        assert!(!series_s_taau_fallback_needed(
            Console::SeriesS,
            false,
            Some("6")
        ));
        assert!(!series_s_taau_fallback_needed(
            Console::SeriesX,
            false,
            None
        ));
    }
}

#[cfg(test)]
mod poke_tests {
    use super::pokes_for;

    const GTA: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

    #[test]
    fn a_poke_for_a_build_writes_only_into_that_build() {
        let launchers = "b99f876b74d4a77f@71b6330:1";
        assert_eq!(pokes_for(launchers, GTA, 0x8000000), [(0x71b6330, 1)]);
        assert_eq!(pokes_for(launchers, "0123456789abcdef", 0x8000000), []);
        assert_eq!(pokes_for("B99F876B74D4A77F@71b6330:1", GTA, 0x8000000), [(0x71b6330, 1)]);
        assert_eq!(pokes_for("71b6330:1,0x10:ff", "0123", 0x8000000), [(0x71b6330, 1), (0x10, 0xff)]);
        assert_eq!(pokes_for("off", GTA, 0x8000000), []);
        assert_eq!(pokes_for(launchers, GTA, 0x1000), []);
        assert_eq!(pokes_for("@71b6330:1", GTA, 0x8000000), []);
    }
}

#[cfg(all(test, windows))]
mod quiet_title_watchdog_tests {
    use super::{QuietTitleWatchdog, keep_quitting, quiet_title_watchdog};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    };

    const GTA: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

    /// Waits (up to 3 s) for the quit flag's bit 0 to become `want`.
    fn wait_for_flag(flag: &AtomicU8, want: u8) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while flag.load(Ordering::SeqCst) & 1 != want && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(flag.load(Ordering::SeqCst) & 1, want, "the quit flag");
    }

    #[test]
    fn dropping_the_guard_stops_and_joins_its_worker() {
        let stop = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let worker_finished = Arc::clone(&finished);
        let worker = std::thread::spawn(move || {
            while !worker_stop.load(Ordering::Acquire) {
                std::thread::park();
            }
            worker_finished.store(true, Ordering::Release);
        });

        drop(QuietTitleWatchdog {
            stop,
            worker: Some(worker),
        });
        assert!(finished.load(Ordering::Acquire));
    }

    #[test]
    fn the_quit_flag_is_set_again_every_half_second() {
        let flag = Arc::new(AtomicU8::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (worker_flag, worker_stop) = (Arc::clone(&flag), Arc::clone(&stop));
        let worker = std::thread::spawn(move || keep_quitting(&worker_flag, &worker_stop));
        wait_for_flag(&flag, 1);
        // The title clears the flag while it starts: it must come back.
        flag.store(0, Ordering::SeqCst);
        wait_for_flag(&flag, 1);
        stop.store(true, Ordering::Release);
        worker.thread().unpark();
        worker.join().unwrap();
    }

    #[test]
    fn a_dropped_guard_writes_to_the_flag_no_more() {
        let flag = Arc::new(AtomicU8::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (worker_flag, worker_stop) = (Arc::clone(&flag), Arc::clone(&stop));
        let worker = std::thread::spawn(move || keep_quitting(&worker_flag, &worker_stop));
        let guard = QuietTitleWatchdog {
            stop,
            worker: Some(worker),
        };
        wait_for_flag(&flag, 1);
        drop(guard);
        // The worker is joined: nothing sets the flag again after the drop.
        flag.store(0, Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(700));
        assert_eq!(flag.load(Ordering::SeqCst), 0, "written after the drop");
    }

    #[test]
    fn unset_or_other_values_leave_the_watchdog_alone() {
        for asked in [None, Some(""), Some("1"), Some("off"), Some("00"), Some(" 1")] {
            assert!(quiet_title_watchdog(0, GTA, asked).is_none(), "{asked:?}");
        }
    }

    #[test]
    fn another_build_is_left_alone() {
        // The hash is checked before any of the image is read.
        assert!(quiet_title_watchdog(0, "0123456789abcdef", Some("0")).is_none());
    }
}

/// Binds imports of the title's acceleration-structure builder to our host
/// DXR 1.1 hooks (`VICTORY_HW_RT=1`) or, when hardware RT is off, to the
/// wrappers that answer its compacted-size queries.
#[cfg(windows)]
struct BuilderWatch<'a>(&'a dyn victory_loader::ImportResolver);

#[cfg(windows)]
impl victory_loader::ImportResolver for BuilderWatch<'_> {
    fn resolve(&self, dll: &str, symbol: &victory_pe::ImportSymbol) -> victory_loader::Resolution {
        use victory_loader::{Provenance, Resolution};
        let found = self.0.resolve(dll, symbol);
        if let Resolution::Found {
            address,
            provenance: Provenance::Title,
        } = found
            && dll.eq_ignore_ascii_case("XboxBvhBuilder.dll")
            && let victory_pe::ImportSymbol::Name { name, .. } = symbol
        {
            if let Some(wrapper) = victory_gpu::bvh::hook(name, address) {
                return Resolution::Found {
                    address: wrapper,
                    provenance: Provenance::Hle,
                };
            }
            if let Some(wrapper) = victory_hle::dxr::hook(name, address) {
                return Resolution::Found {
                    address: wrapper,
                    provenance: Provenance::Title,
                };
            }
        }
        found
    }
}

#[cfg(not(windows))]
pub fn run(_: &Path, _: Unimplemented, _: bool, _: bool, _: Console) -> Result<()> {
    anyhow::bail!("running titles requires Windows")
}
