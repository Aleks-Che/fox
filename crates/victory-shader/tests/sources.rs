//! `victory_shader::sources` (part of what identifies the translator, and so
//! of every kept translation's key) holds every source of the crate but the
//! data entries of the rules by hash, the scoped subsystems and the files
//! only tests compile or `translate` never runs, each exactly once.
//!
//! Here, not in `src/`: `lib.rs` is among the sources, and a test added to
//! it would change the key of every kept translation.

use std::path::{Path, PathBuf};

/// What a file of data entries begins with (`emit/by_hash/`): each program's
/// key takes its own entries, not the translator's.
const DATA_ENTRIES: &str = "// The entries of ";

/// Whether `name` (relative to `src`, `/`-separated) is a module only tests
/// compile: its parent declares `mod <stem>;` under a `#[cfg(...test...)]`
/// attribute, or the parent file is itself such a module (the submodules of
/// `valu_tests` and `wave64_tests`). Such a file is never compiled into the
/// translator, so editing it must not change every kept translation's key.
fn test_only(src: &Path, name: &str) -> bool {
    let path = Path::new(name);
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else { return false };
    let dir = path.parent().unwrap_or(Path::new(""));
    // The parent module: `dir/mod.rs`, or `dir.rs` beside the folder, or
    // `lib.rs` for a file at the top.
    let parents = if dir.as_os_str().is_empty() {
        vec![src.join("lib.rs")]
    } else {
        vec![src.join(dir).join("mod.rs"), src.join(dir.with_extension("rs"))]
    };
    let decl = format!("mod {stem};");
    for parent in parents.iter().filter(|p| p.is_file()) {
        let text = std::fs::read_to_string(parent).unwrap();
        let normalized = text.replace("\r\n", "\n");
        let lines: Vec<&str> = normalized.lines().map(str::trim).collect();
        let Some(at) = lines.iter().position(|l| *l == decl) else { continue };
        let cfg_test = at > 0 && lines[at - 1].starts_with("#[cfg(") && lines[at - 1].contains("test");
        if cfg_test {
            return true;
        }
        // The parent itself may be a test module (`valu_tests/cost_checks`).
        let rel = parent.strip_prefix(src).unwrap().to_string_lossy().replace('\\', "/");
        if rel != name && test_only(src, &rel) {
            return true;
        }
    }
    false
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

const SCOPED: &[&str] = &[
    "emit/intersect.rs",
    "emit/lower/buffer_store.rs",
    "emit/lower/cube_array.rs",
    "emit/lower/memory.rs",
    "emit/lower/minmax.rs",
    "emit/lower/pair.rs",
    "emit/lower/perm.rs",
    "emit/lower/round16.rs",
    "emit/meshcounts.rs",
    "emit/meshexact.rs",
    "emit/own_bits.rs",
    "emit/postfx.rs",
    "emit/rayquery.rs",
    "emit/reflection_fullres.rs",
    "emit/sites/plan.rs",
    "emit/water_tile_append.rs",
];

const AUX: &[&str] = &[
    "emit/census_tests.rs",
    "emit/crosslane_tests.rs",
    "emit/cube_lod_tests.rs",
    "emit/diff_tests.rs",
    "emit/dims_tests.rs",
    "emit/ds_permute_tests.rs",
    "emit/filter3d_tests.rs",
    "emit/folded_join_tests.rs",
    "emit/folded_tests.rs",
    "emit/host.rs",
    "emit/intersect_tests.rs",
    "emit/lds_loop_tests.rs",
    "emit/lds_sub_tests.rs",
    "emit/lower/buffer_store_tests.rs",
    "emit/lower/tests.rs",
    "emit/permlane_tests.rs",
    "emit/probe_tests.rs",
    "emit/rect.rs",
    "emit/sample_offsets_tests.rs",
    "emit/size_tests.rs",
    "emit/validator.rs",
    "emit/valu_tests.rs",
    "emit/valu_tests/cost_checks.rs",
    "emit/water_tiles_tests.rs",
    "emit/waterfall_tests.rs",
    "emit/wave64_tests.rs",
    "emit/wave64_tests/lockstep_tests.rs",
];

#[test]
fn sources_holds_every_source_but_the_data_entries_once() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    files.sort();
    let core = victory_shader::sources();
    let scoped = victory_shader::scoped_sources();
    let aux = victory_shader::aux_sources();
    let mut code = 0;
    let mut missing = Vec::new();
    for path in &files {
        let text = std::fs::read_to_string(path).unwrap();
        let name = path
            .strip_prefix(&src)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let in_core = core.iter().any(|s| *s == text);
        let in_scoped = scoped.iter().any(|s| *s == text);
        let in_aux = aux.iter().any(|s| *s == text);
        if text.starts_with(DATA_ENTRIES) {
            assert!(
                name.starts_with("emit/by_hash/") || name == "emit/sites/table.rs",
                "{name}: data entries outside `emit/by_hash/` and `emit/sites/table.rs`"
            );
            assert!(
                !in_core && !in_scoped && !in_aux,
                "{name}: data entries are not the translator's sources"
            );
        } else {
            if test_only(&src, &name) {
                assert!(
                    !in_core && !in_scoped,
                    "{name}: only tests compile it; it is not the translator's source"
                );
            }
            code += 1;
            let count = usize::from(in_core) + usize::from(in_scoped) + usize::from(in_aux);
            assert!(
                count <= 1,
                "{name}: listed across multiple source buckets ({in_core}/{in_scoped}/{in_aux})"
            );
            if count == 0 {
                missing.push(name.clone());
            }
            if SCOPED.contains(&name.as_str()) {
                assert!(in_scoped, "{name}: expected in `scoped_sources`");
            } else if AUX.contains(&name.as_str()) {
                assert!(in_aux, "{name}: expected in `aux_sources`");
            } else {
                assert!(in_core, "{name}: expected in core `sources`");
            }
        }
    }
    assert!(
        missing.is_empty(),
        "sources not in `victory_shader::{{sources,scoped_sources,aux_sources}}`: {missing:?}"
    );
    assert_eq!(
        code,
        core.len() + scoped.len() + aux.len(),
        "`victory_shader` source lists hold an entry twice"
    );
}

/// Core reaches the scoped subsystems only at these sites, and `rules_for`
/// feeds every scoped subsystem's digest under a gate: a new call site or a
/// subsystem missing from `rules_for` means a translation could be served
/// stale — audit the cache keys.
#[test]
fn core_reaches_scoped_only_at_known_sites() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    files.sort();

    // How core names the scoped subsystems: module paths, the lowering's
    // method calls into them, and the module declarations themselves.
    const PATTERNS: &[&str] = &[
        "own_bits::",
        "intersect::",
        "rayquery::",
        "self.synthetic(",
        "pair::",
        "cube_array::",
        "cube_arrays(",
        "round16::",
        "water_tile_append::",
        "self.max_min(",
        "self.med3(",
        "self.lds_sub(",
        ".partial_typed_buffer_store(",
        "mod own_bits;",
        "mod water_tile_append;",
        "mod round16;",
        "mod buffer_store;",
        "mod memory;",
        "mod minmax;",
        "mod cube_array;",
        "pub(super) mod pair;",
        "pub(super) mod intersect;",
        "pub(super) mod rayquery;",
        "mod plan;",
        "plan::",
        "use cube_array::cube_arrays;",
        "meshexact::",
        "meshcounts::",
        "mod meshexact;",
        "mod meshcounts;",
        "self.mesh_exact_live(",
        "self.mesh_counts_at(",
        "self.mesh_check_primitive(",
        "self.mesh_exact_guard(",
        "mod perm;",
        "self.perm_constant(",
        "self.perm_dynamic(",
        "self.indexed_read(",
        "mod reflection_fullres;",
        "reflection_fullres::",
        "mod postfx;",
        "postfx::",
    ];

    let mut actual_refs: Vec<(String, String)> = Vec::new();
    for path in &files {
        let name = path
            .strip_prefix(&src)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let text = std::fs::read_to_string(path).unwrap();
        if SCOPED.contains(&name.as_str())
            || AUX.contains(&name.as_str())
            || name.starts_with("emit/by_hash/")
            || name == "emit/sites/table.rs"
            || text.starts_with(DATA_ENTRIES)
        {
            continue;
        }
        for raw_line in text.lines() {
            let trimmed = raw_line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            if PATTERNS.iter().any(|p| trimmed.contains(p)) {
                actual_refs.push((name.clone(), trimmed.to_owned()));
            }
        }
    }

    let expected_refs: Vec<(String, String)> = vec![
        ("emit/by_hash.rs", "pub fn postfx_key(rules: [u8; 32], strips: super::postfx::Strips) -> [u8; 32] {"),
        ("emit/by_hash.rs", "super::meshexact::mesh_exact(),"),
        ("emit/by_hash.rs", "if super::reflection_fullres::matches_code(len, fnv) || lds.is_some() {"),
        ("emit/by_hash.rs", "mode: super::meshexact::MeshExact,"),
        ("emit/by_hash.rs", "f.u64(u64::from(mode == super::meshexact::MeshExact::Live));"),
        ("emit/by_hash.rs", "use super::super::meshexact::MeshExact;"),
        ("emit/by_hash.rs", "use super::super::postfx::Strips;"),
        ("emit/lower.rs", "pub(super) mod intersect;"),
        ("emit/lower.rs", "pub(super) mod rayquery;"),
        ("emit/lower.rs", "mod meshcounts;"),
        ("emit/lower.rs", "mod round16;"),
        ("emit/lower.rs", "mod buffer_store;"),
        ("emit/lower.rs", "mod memory;"),
        ("emit/lower.rs", "pub(super) mod pair;"),
        ("emit/lower.rs", "mod minmax;"),
        ("emit/lower.rs", "mod cube_array;"),
        ("emit/lower.rs", "use cube_array::cube_arrays;"),
        ("emit/lower.rs", "mod perm;"),
        ("emit/lower.rs", "ray_queries: HashMap<u32, rayquery::OpenQuery>,"),
        ("emit/lower.rs", "mesh_mode: super::meshexact::MeshExact,"),
        ("emit/lower.rs", "mesh_plan: Option<super::meshexact::Plan>,"),
        ("emit/lower.rs", "own_bits: super::own_bits::OwnBits,"),
        ("emit/lower.rs", "mode16: round16::Mode,"),
        ("emit/lower.rs", "s.lds_dwords += (9 + pair::AREA_DWORDS) * pair_waves;"),
        ("emit/lower.rs", "let (mut mesh_mode, mut mesh_plan, mut mesh_class) = (super::meshexact::MeshExact::Off, None, None);"),
        ("emit/lower.rs", "mesh_mode = super::meshexact::mesh_exact();"),
        ("emit/lower.rs", "if mesh_mode != super::meshexact::MeshExact::Off {"),
        ("emit/lower.rs", "match super::meshexact::plan(p, &blocks, GS_ALLOC_REQ) {"),
        ("emit/lower.rs", "super::own_bits::find(p, x.st, std::env::var_os(\"VICTORY_WAVE_WHY\").is_some())"),
        ("emit/lower.rs", "mode16: round16::Mode::Default,"),
        ("emit/lower.rs", "cube_arrays: cube_arrays(p, x.res),"),
        ("emit/lower.rs", "let round_modes = round16::block_entries(p);"),
        ("emit/lower.rs", "self.mode16 = round_modes.as_ref().map_or(round16::Mode::Default, |modes| modes[b]);"),
        ("emit/lower.rs", "self.mode16 = round16::after(&p.blocks[b].insts[i], self.mode16);"),
        ("emit/lower.rs", "self.mode16 = round16::after(&p.blocks[b].insts[j], self.mode16);"),
        ("emit/lower.rs", "self.mesh_counts_at().map_err(|w| unsupported(0, w))?;"),
        ("emit/lower.rs", "super::meshexact::tally(class);"),
        ("emit/lower.rs", "round16::Mode::Explicit(0) => self.f16_nearest(f),"),
        ("emit/lower.rs", "round16::Mode::Explicit(3) => self.f16_toward_zero(f),"),
        ("emit/lower.rs", "if self.mesh_exact_live() {"),
        ("emit/lower.rs", "None if op == \"sub_u32\" => self.lds_sub(p, v0),"),
        ("emit/lower.rs", "return self.synthetic(inst, b, i, s).map_err(|why| unsupported(offset, why));"),
        ("emit/lower.rs", "self.indexed_read(c, m0, regs)"),
        ("emit/lower.rs", "\"v_max_f32\" => self.max_min(true, a, bb),"),
        ("emit/lower.rs", "_ => self.max_min(false, a, bb),"),
        ("emit/lower.rs", "let t = self.max_min(true, a, bb);"),
        ("emit/lower.rs", "self.max_min(true, t, cc)"),
        ("emit/lower.rs", "let t = self.max_min(false, a, bb);"),
        ("emit/lower.rs", "self.max_min(false, t, cc)"),
        ("emit/lower.rs", "_ => self.med3(a, bb, cc),"),
        ("emit/lower.rs", "\"v_max_f16\" => self.max_min(true, a, b),"),
        ("emit/lower.rs", "_ => self.max_min(false, a, b),"),
        ("emit/lower.rs", "let t = self.max_min(true, a, b);"),
        ("emit/lower.rs", "self.max_min(true, t, acc)"),
        ("emit/lower.rs", "let t = self.max_min(false, a, b);"),
        ("emit/lower.rs", "self.max_min(false, t, acc)"),
        ("emit/lower.rs", "_ => self.med3(a, b, acc),"),
        ("emit/lower.rs", "\"min_f16\" => self.max_min(false, xs[0], xs[1]),"),
        ("emit/lower.rs", "\"max_f16\" => self.max_min(true, xs[0], xs[1]),"),
        ("emit/lower.rs", "Ok(x) => self.perm_constant(a, b, x),"),
        ("emit/lower.rs", "Err(sv) => self.perm_dynamic(a, b, sv),"),
        ("emit/lower.rs", ".partial_typed_buffer_store(site, src, u, h, element, &vals, count, guard);"),
        ("emit/lower.rs", "let mesh_guard = self.mesh_exact_guard(mesh_guard, flat, primitive);"),
        ("emit/lower.rs", "let guard = self.mesh_exact_guard(guard, flat, true);"),
        ("emit/lower.rs", "let culled = self.mesh_check_primitive(culled, indices);"),
        ("emit/mod.rs", "mod meshexact;"),
        ("emit/mod.rs", "mod own_bits;"),
        ("emit/mod.rs", "mod postfx;"),
        ("emit/mod.rs", "pub use meshexact::{MeshExact, mesh_exact, mesh_exact_setting, summary as mesh_exact_summary};"),
        ("emit/mod.rs", "pub use postfx::{Strips, postfx_strips_for, with_postfx_strips};"),
        ("emit/mod.rs", "pub use lower::intersect::shadow_rays_lit;"),
        ("emit/mod.rs", "lower::intersect::bvh_miss()"),
        ("emit/mod.rs", "lower::pair::PROGRAM_KEY.set(program_key(container));"),
        ("emit/mod.rs", "lower::pair::keep_out(container);"),
        ("emit/mod.rs", "lower::intersect::note_program(container);"),
        ("emit/mod.rs", "mod reflection_fullres;"),
        ("emit/mod.rs", "mod water_tile_append;"),
        ("emit/mod.rs", "if lower::host_max_wave() == 32 && c.digest == water_tile_append::CONTAINER_ID {"),
        ("emit/mod.rs", "water_tile_append::rewrite(&mut native)?;"),
        ("emit/mod.rs", "} else if c.digest != water_tile_append::CONTAINER_ID {"),
        ("emit/mod.rs", "postfx::apply(&mut native);"),
        ("emit/mod.rs", "reflection_fullres::rewrite(&mut native);"),
        ("emit/mod.rs", "if by_hash::nvidia_pair_first(c) && !wide_off && lower::pair::pair_allowed() {"),
        ("emit/mod.rs", "if several && !wide_on && !wide_off && lower::pair::pair_allowed() {"),
        ("emit/mod.rs", "if groups && lower::pair::pair_allowed() && cs.threads.iter().product::<u32>() % 64 == 0"),
        ("emit/sites.rs", "mod plan;"),
        ("emit/sites.rs", "pub(crate) use plan::note;"),
        ("emit/sites.rs", "plan::substituted(c, native, p)"),
    ]
    .into_iter()
    .map(|(f, s)| (f.to_owned(), s.to_owned()))
    .collect();
    assert_eq!(
        actual_refs, expected_refs,
        "core references to scoped subsystems changed; audit cache keys!"
    );

    // Every scoped subsystem's digest is fed in `rules_for` (the gates there
    // are the conservative supersets of the sites above).
    let rules = std::fs::read_to_string(src.join("emit/by_hash.rs")).unwrap();
    for name in [
        "SCOPED_OWN_BITS",
        "SCOPED_INTERSECT",
        "SCOPED_PAIR",
        "SCOPED_WATER_TILE",
        "SCOPED_CUBE_ARRAY",
        "SCOPED_MINMAX",
        "SCOPED_ROUND16",
        "SCOPED_BUFFER_STORE",
        "SCOPED_MEMORY",
        "SCOPED_RAYQUERY",
        "SCOPED_SITES_PLAN",
        "SCOPED_MESHEXACT",
        "SCOPED_MESHCOUNTS",
        "SCOPED_PERM",
        "SCOPED_REFLECTION_FULLRES",
        "SCOPED_POSTFX",
    ] {
        assert!(
            rules.contains(name),
            "{name} is not fed in `rules_for`: its programs would keep stale translations"
        );
    }
    assert_eq!(victory_shader::scoped_sources().len(), 16);
}

/// Only a module its parent declares for tests (or a submodule of one) is
/// exempt; a module the translator compiles is not, even one that holds
/// `#[cfg(test)]` blocks of its own (`emit/lower.rs`).
#[test]
fn only_modules_declared_for_tests_are_left_out() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for name in [
        "emit/census_tests.rs",
        "emit/lower/tests.rs",
        "emit/lower/buffer_store_tests.rs",
        "emit/valu_tests/cost_checks.rs",
        "emit/wave64_tests/lockstep_tests.rs",
    ] {
        assert!(test_only(&src, name), "{name}");
    }
    for name in ["emit/lower.rs", "emit/mod.rs", "lib.rs", "emit/bitcode/opt.rs", "emit/by_hash.rs"] {
        assert!(!test_only(&src, name), "{name}");
    }
    let sources = victory_shader::sources();
    let tests = std::fs::read_to_string(src.join("emit/census_tests.rs")).unwrap();
    assert!(
        !sources.iter().any(|s| *s == tests),
        "census tests in the translator's key"
    );
}

/// `rules_for` of bytes that are no container is `NO_RULES`, and the digest
/// is stable for the same bytes (the cache key must not drift between runs).
#[test]
fn rules_of_no_container_are_no_rules() {
    assert_eq!(victory_shader::emit::rules_for(b"not a container"), victory_shader::emit::NO_RULES);
    assert_eq!(victory_shader::emit::rules_for(&[]), victory_shader::emit::NO_RULES);
}
