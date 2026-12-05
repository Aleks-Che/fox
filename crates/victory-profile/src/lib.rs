//! A title profile: what the engine knows of one title, read at start from a
//! file kept outside the repository (`docs/title-profile-format.md`).
//!
//! The engine is generic; everything that knows one title lives in a profile:
//! patch sites in its executable (each guarded by a hash of the stock bytes,
//! applied group by group, all or nothing), its shaders by identity with the
//! role each plays for the engine, and named data tables. Without a profile
//! the engine runs the title as generically as it can.
//!
//! A profile is for one executable, named by the BLAKE3 hash of its file.
//! One for another executable is refused whole; a group whose stock bytes
//! differ is skipped whole; a table whose hash differs is refused. Each
//! refusal is said once, with file names and hashes, never title words.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The format number this engine reads.
pub const FORMAT: u32 = 1;

/// The name of a profile file.
pub const FILE: &str = "profile.toml";

/// The roles a shader can play for the engine. A role names what the engine
/// does with the shader, never what the title calls it. Families end in `.`:
/// any role under them is accepted (`ambient.depth`, `water.light`, `pass.3`).
pub const ROLES: &[&str] = &[
    "lds_unbounded",
    "bake",
    "bake_geometry",
    "interface_composite",
    "scene_kernel_64",
    "wave_wide",
    "wave_wide_refused",
    "meet_lowering",
    "tile_list_append",
    "tiled_light_writers",
    "tile_list_local_plain",
    "shadow_rays",
    "leave_out",
    "early_pipeline",
    "scene_input",
    "face_shapes",
    "rt_resolve",
    "probe_ray_activation",
    "cull_census",
    "ambient.",
    "water.",
    "pass.",
];

/// The roles that decide how a shader is translated: they, and the code
/// patches, make the profile's [`Profile::translation_key`].
pub const TRANSLATOR_ROLES: &[&str] =
    &["scene_kernel_64", "wave_wide", "wave_wide_refused", "meet_lowering", "tile_list_append", "tiled_light_writers", "tile_list_local_plain", "shadow_rays", "lds_unbounded"];

/// Whether `role` is one the engine knows ([`ROLES`]).
pub fn known_role(role: &str) -> bool {
    ROLES.iter().any(|&known| if let Some(family) = known.strip_suffix('.') { role.len() > family.len() + 1 && role.starts_with(known) } else { role == known })
}

/// How a shader is told: the engine's 16-hex hash of its program; the
/// 16-byte digest its container carries (what the translator has at hand);
/// or the length and FNV-1a hash of its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ShaderId {
    Hash(u64),
    Digest([u8; 16]),
    Name { len: u32, fnv: u64 },
}

/// A patch of a shader's own code before translation: at `offset` in the
/// program, the bytes `expect` are replaced by `replace` (both the same
/// length). A shader whose bytes there differ is left as it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodePatch {
    pub offset: u32,
    pub expect: Vec<u8>,
    pub replace: Vec<u8>,
}

/// The values a patch template can ask for, each filled in by the engine
/// from its own settings (never from the profile), with its width:
/// `rate` and `sim_rate` (the frame rate the program is given, and the rate
/// its shortest timer step is made of: the same, or 1000 for no limit),
/// `output_width` and `output_height` (the display mode), `scanout_bytes`
/// (the scanout buffers' reservation for that mode), `scene_scale` (the
/// scene's scale of the output), `upscaler_mode` and `upscaler_scale` (the
/// FidelityFX quality mode and its scale).
pub const VALUES: &[(&str, Width)] = &[
    ("rate", Width::U32),
    ("sim_rate", Width::U32),
    ("output_width", Width::U32),
    ("output_height", Width::U32),
    ("scanout_bytes", Width::U32),
    ("scene_scale", Width::F32),
    ("upscaler_mode", Width::U8),
    ("upscaler_scale", Width::F32),
];

/// How a template value is written (little-endian).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Width {
    U8,
    U32,
    F32,
}

impl Width {
    fn len(self) -> usize {
        match self {
            Width::U8 => 1,
            Width::U32 | Width::F32 => 4,
        }
    }

    fn word(self) -> &'static str {
        match self {
            Width::U8 => "u8",
            Width::U32 => "u32",
            Width::F32 => "f32",
        }
    }
}

/// One byte of a patch's template: kept as it is, written, or part of a
/// value the engine fills in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Piece {
    Keep,
    Byte(u8),
    Value(&'static str, Width),
}

/// What must be at a site before it is patched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stock {
    /// The BLAKE3 hash of the bytes.
    Hash([u8; 32]),
    /// The bytes themselves.
    Exact(Vec<u8>),
}

/// A site of a patch group: what must be at `offset` of the executable's
/// image (`stock_len` bytes) and the template written there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Patch {
    pub offset: u64,
    pub stock_len: usize,
    pub stock: Stock,
    pub replace: Vec<Piece>,
}

/// The engine's values for a group's templates ([`VALUES`]).
#[derive(Clone, Debug, Default)]
pub struct Values(HashMap<&'static str, Vec<u8>>);

impl Values {
    fn known(name: &str, width: Width) -> &'static str {
        let (known, w) = VALUES.iter().find(|(n, _)| *n == name).copied().unwrap_or_else(|| panic!("{name} is not a template value"));
        assert_eq!(w, width, "{name} is written as {}", w.word());
        known
    }

    pub fn u32(mut self, name: &str, v: u32) -> Self {
        self.0.insert(Self::known(name, Width::U32), v.to_le_bytes().to_vec());
        self
    }

    pub fn f32(mut self, name: &str, v: f32) -> Self {
        self.0.insert(Self::known(name, Width::F32), v.to_le_bytes().to_vec());
        self
    }

    pub fn u8(mut self, name: &str, v: u8) -> Self {
        self.0.insert(Self::known(name, Width::U8), vec![v]);
        self
    }
}

/// Parses a template: hex bytes, `..` for a byte kept, `{name:width}` for a
/// value of [`VALUES`]; spaces are ignored. `Err` names what is wrong.
fn template(text: &str) -> Result<Vec<Piece>, String> {
    let text: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let mut pieces = Vec::new();
    let mut rest = text.as_str();
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("..") {
            pieces.push(Piece::Keep);
            rest = after;
        } else if let Some(after) = rest.strip_prefix('{') {
            let end = after.find('}').ok_or("an unclosed {")?;
            let (name, width) = after[..end].split_once(':').ok_or("a value without its width")?;
            let (known, w) = VALUES.iter().find(|(n, _)| *n == name).copied().ok_or_else(|| format!("the value {name} is not one the engine fills in"))?;
            if w.word() != width {
                return Err(format!("the value {name} is written as {}, not {width}", w.word()));
            }
            pieces.extend(std::iter::repeat_n(Piece::Value(known, w), w.len()));
            rest = &after[end + 1..];
        } else {
            let byte = rest.get(..2).and_then(|b| u8::from_str_radix(b, 16).ok()).ok_or("not hex bytes")?;
            pieces.push(Piece::Byte(byte));
            rest = &rest[2..];
        }
    }
    if pieces.is_empty() { Err("empty".into()) } else { Ok(pieces) }
}

/// Why a profile, a group or a table was not used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The file could not be read or parsed.
    Unreadable(String),
    /// A format this engine does not read.
    Format(u32),
    /// For another executable: the profile's hash and the executable's.
    Image { profile: String, executable: String },
    /// An entry is malformed: which, and why.
    Entry(String),
    /// A group's site whose stock bytes differ (or cannot be read): the
    /// group and the site's offset.
    Stock { group: String, offset: u64 },
    /// No such group, or table.
    Missing(String),
    /// A group whose template asks for a value the engine did not give: the
    /// group and the value.
    Value { group: String, value: String },
    /// A table's file is not there, or its hash differs.
    Table(String),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::Unreadable(why) => write!(f, "the title profile could not be read: {why}"),
            Refused::Format(n) => write!(f, "the title profile is of format {n}; this engine reads {FORMAT}"),
            Refused::Image { profile, executable } => {
                write!(f, "the title profile is for the executable {profile}, not for this one ({executable})")
            }
            Refused::Entry(why) => write!(f, "a title profile entry is malformed: {why}"),
            Refused::Stock { group, offset } => {
                write!(f, "the patch group {group} does not match this executable at {offset:#x}: not applied")
            }
            Refused::Missing(what) => write!(f, "the title profile has no {what}"),
            Refused::Value { group, value } => write!(f, "the patch group {group} needs the value {value}, which this run has not: not applied"),
            Refused::Table(why) => write!(f, "a title profile table was refused: {why}"),
        }
    }
}

/// A profile as read: the executable it is for, its patch groups, its
/// shaders by role, and its tables (name, file, hash; each file's path is
/// the directory it was read from joined with the name).
#[derive(Debug, Default)]
pub struct Profile {
    image: [u8; 32],
    groups: HashMap<String, Vec<Patch>>,
    /// Groups refused when read, and why.
    refused: HashMap<String, String>,
    places: HashMap<String, u64>,
    shaders: HashMap<String, Vec<ShaderId>>,
    code: HashMap<(String, ShaderId), Vec<CodePatch>>,
    tables: HashMap<String, (PathBuf, [u8; 32])>,
}

// Only the format number, read before the rest (a newer format may have keys
// this one refuses).
#[derive(serde::Deserialize)]
struct FormatOnly {
    format: u32,
}

// The file as written (`docs/title-profile-format.md`).
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    // (Checked through `FormatOnly` before; named here so that the key is
    // not refused as unknown.)
    #[serde(rename = "format")]
    _format: u32,
    image: ImageEntry,
    #[serde(default)]
    patch: Vec<PatchEntry>,
    #[serde(default)]
    shader: Vec<ShaderEntry>,
    #[serde(default)]
    table: Vec<TableEntry>,
    #[serde(default)]
    code_patch: Vec<CodePatchEntry>,
    #[serde(default)]
    place: Vec<PlaceEntry>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PlaceEntry {
    name: String,
    #[serde(default)]
    offset: Option<u64>,
    #[serde(default)]
    value: Option<u64>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CodePatchEntry {
    role: String,
    #[serde(default)]
    hash: Option<String>,
    #[serde(default)]
    digest: Option<String>,
    offset: u32,
    expect: String,
    replace: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ImageEntry {
    blake3: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchEntry {
    group: String,
    offset: u64,
    #[serde(default)]
    stock_len: Option<usize>,
    #[serde(default)]
    stock_blake3: Option<String>,
    #[serde(default)]
    stock: Option<String>,
    replace: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ShaderEntry {
    role: String,
    #[serde(default)]
    hash: Option<String>,
    #[serde(default)]
    digest: Option<String>,
    #[serde(default)]
    name_len: Option<u32>,
    #[serde(default)]
    name_fnv: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TableEntry {
    name: String,
    file: String,
    blake3: String,
}

/// A shader's identity from an entry: exactly one of a 16-hex `hash`, a
/// 32-hex `digest`, or `name_len` with a 16-hex `name_fnv`.
fn shader_id(role: &str, hash: Option<&str>, digest: Option<&str>, name_len: Option<u32>, name_fnv: Option<&str>) -> Result<ShaderId, Refused> {
    let bad = |what: &str| Refused::Entry(format!("shader of role {role}: {what}"));
    match (hash, digest, name_len, name_fnv) {
        (Some(h), None, None, None) => {
            let h = h.trim();
            if h.len() != 16 {
                return Err(bad("hash is not 16 hex digits"));
            }
            Ok(ShaderId::Hash(u64::from_str_radix(h, 16).map_err(|_| bad("hash"))?))
        }
        (None, Some(d), None, None) => {
            let d = hex(d).and_then(|b| <[u8; 16]>::try_from(b).ok()).ok_or_else(|| bad("digest is not 32 hex digits"))?;
            Ok(ShaderId::Digest(d))
        }
        (None, None, Some(len), Some(fnv)) => {
            let fnv = fnv.trim();
            if fnv.len() != 16 {
                return Err(bad("name_fnv is not 16 hex digits"));
            }
            Ok(ShaderId::Name { len, fnv: u64::from_str_radix(fnv, 16).map_err(|_| bad("name_fnv"))? })
        }
        _ => Err(bad("give one of hash, digest, or name_len with name_fnv")),
    }
}

/// Hex digits to bytes; `None` for an odd length or a non-hex digit.
fn hex(text: &str) -> Option<Vec<u8>> {
    let text = text.trim();
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok()).collect()
}

/// A 32-byte hash written in hex.
fn hash32(text: &str, what: &str) -> Result<[u8; 32], Refused> {
    hex(text).and_then(|b| <[u8; 32]>::try_from(b).ok()).ok_or_else(|| Refused::Entry(format!("{what}: not 64 hex digits")))
}

/// A hash written in hex, for the lines.
pub fn hex_of(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl Profile {
    /// Reads a profile from `text`, for the executable whose file hashes to
    /// `executable`; its tables are looked for in `dir`.
    pub fn parse(text: &str, dir: &Path, executable: &[u8; 32]) -> Result<Profile, Refused> {
        let format: FormatOnly = toml::from_str(text).map_err(|e| Refused::Unreadable(e.to_string()))?;
        if format.format != FORMAT {
            return Err(Refused::Format(format.format));
        }
        let file: File = toml::from_str(text).map_err(|e| Refused::Unreadable(e.to_string()))?;
        let image = hash32(&file.image.blake3, "image")?;
        if &image != executable {
            return Err(Refused::Image { profile: hex_of(&image), executable: hex_of(executable) });
        }
        let mut profile = Profile { image, ..Profile::default() };
        for p in file.patch {
            let what = format!("patch {} at {:#x}", p.group, p.offset);
            let replace = match template(&p.replace) {
                Ok(replace) => replace,
                // A value the engine does not fill in refuses the group, not
                // the profile (a newer engine's group in an older one).
                Err(why) if why.contains("not one the engine fills in") => {
                    tracing::warn!(group = %p.group, why = %why, "a title profile patch group asks for a value this engine does not fill in: the group is refused");
                    profile.refused.insert(p.group.clone(), why);
                    continue;
                }
                Err(why) => return Err(Refused::Entry(format!("{what}: replace: {why}"))),
            };
            let (stock, stock_len) = match (&p.stock_blake3, &p.stock) {
                (Some(h), None) => (Stock::Hash(hash32(h, &what)?), p.stock_len.unwrap_or(replace.len())),
                (None, Some(x)) => {
                    let bytes = hex(x).filter(|b| !b.is_empty()).ok_or_else(|| Refused::Entry(format!("{what}: stock is not hex bytes")))?;
                    if p.stock_len.is_some_and(|n| n != bytes.len()) {
                        return Err(Refused::Entry(format!("{what}: stock_len is not the length of stock")));
                    }
                    let n = bytes.len();
                    (Stock::Exact(bytes), n)
                }
                _ => return Err(Refused::Entry(format!("{what}: give stock_blake3 or stock, one of them"))),
            };
            if stock_len < replace.len() {
                return Err(Refused::Entry(format!("{what}: the template is longer than the stock bytes checked")));
            }
            profile.groups.entry(p.group).or_default().push(Patch { offset: p.offset, stock_len, stock, replace });
        }
        for g in profile.refused.keys() {
            profile.groups.remove(g);
        }
        for pl in file.place {
            let at = match (pl.offset, pl.value) {
                (Some(v), None) | (None, Some(v)) => v,
                _ => return Err(Refused::Entry(format!("place {}: give offset or value, one of them", pl.name))),
            };
            profile.places.insert(pl.name, at);
        }
        // No two sites may touch the same bytes, in one group or in two.
        let mut sites: Vec<(u64, u64, &str)> =
            profile.groups.iter().flat_map(|(g, ps)| ps.iter().map(move |p| (p.offset, p.offset + p.stock_len as u64, g.as_str()))).collect();
        sites.sort_unstable();
        if let Some(w) = sites.windows(2).find(|w| w[1].0 < w[0].1) {
            return Err(Refused::Entry(format!("patch sites at {:#x} ({}) and {:#x} ({}) overlap", w[0].0, w[0].2, w[1].0, w[1].2)));
        }
        for s in file.shader {
            if !known_role(&s.role) {
                tracing::warn!(role = %s.role, "a title profile shader's role is not one this engine knows: left out");
                continue;
            }
            let id = shader_id(&s.role, s.hash.as_deref(), s.digest.as_deref(), s.name_len, s.name_fnv.as_deref())?;
            profile.shaders.entry(s.role).or_default().push(id);
        }
        for c in file.code_patch {
            if !known_role(&c.role) {
                tracing::warn!(role = %c.role, "a title profile code patch's role is not one this engine knows: left out");
                continue;
            }
            let id = shader_id(&c.role, c.hash.as_deref(), c.digest.as_deref(), None, None)?;
            let (Some(expect), Some(replace)) = (hex(&c.expect), hex(&c.replace)) else {
                return Err(Refused::Entry(format!("code patch of role {} at {:#x}: expect and replace must be hex", c.role, c.offset)));
            };
            if expect.len() != replace.len() || expect.is_empty() {
                return Err(Refused::Entry(format!("code patch of role {} at {:#x}: expect and replace differ in length", c.role, c.offset)));
            }
            profile.code.entry((c.role, id)).or_default().push(CodePatch { offset: c.offset, expect, replace });
        }
        for t in file.table {
            let plain = Path::new(&t.file).file_name().is_some_and(|n| n == std::ffi::OsStr::new(&t.file));
            if !plain || t.file.contains([':', '/', '\\']) || t.file.contains("..") {
                return Err(Refused::Entry(format!("table {}: its file must lie beside the profile", t.name)));
            }
            let hash = hash32(&t.blake3, &format!("table {}", t.name))?;
            profile.tables.insert(t.name, (dir.join(t.file), hash));
        }
        Ok(profile)
    }

    /// The executable this profile is for.
    pub fn image(&self) -> &[u8; 32] {
        &self.image
    }

    /// The shaders that play `role` (none if the profile names none).
    pub fn shaders(&self, role: &str) -> &[ShaderId] {
        self.shaders.get(role).map_or(&[], Vec::as_slice)
    }

    /// Every role the profile names shaders for.
    pub fn roles(&self) -> impl Iterator<Item = &str> {
        self.shaders.keys().map(String::as_str)
    }

    /// Whether shader `id` plays `role`.
    pub fn plays(&self, id: ShaderId, role: &str) -> bool {
        self.shaders(role).contains(&id)
    }

    /// The patches of shader `id`'s code for `role` (none if the profile has
    /// none).
    pub fn code_patches(&self, role: &str, id: ShaderId) -> &[CodePatch] {
        self.code.get(&(role.to_string(), id)).map_or(&[], Vec::as_slice)
    }

    /// A digest of what in the profile decides how shaders are translated
    /// (the shaders of [`TRANSLATOR_ROLES`] and every code patch), for the
    /// shader cache's key: a profile that changes a translation makes the
    /// cached one stale, one that changes only other roles does not. Bytes
    /// written explicitly (a tag a kind of entry, fixed widths, lengths in
    /// front of strings and byte runs), with the format number first.
    pub fn translation_key(&self) -> [u8; 32] {
        fn id_bytes(id: &ShaderId) -> Vec<u8> {
            match *id {
                ShaderId::Hash(h) => [&[1u8][..], &h.to_le_bytes()].concat(),
                ShaderId::Digest(d) => [&[2u8][..], &d].concat(),
                ShaderId::Name { len, fnv } => [&[3u8][..], &len.to_le_bytes(), &fnv.to_le_bytes()].concat(),
            }
        }
        fn run(h: &mut blake3::Hasher, bytes: &[u8]) {
            h.update(&(bytes.len() as u64).to_le_bytes());
            h.update(bytes);
        }
        let mut h = blake3::Hasher::new();
        h.update(&FORMAT.to_le_bytes());
        for &role in TRANSLATOR_ROLES {
            let mut ids: Vec<Vec<u8>> = self.shaders(role).iter().map(id_bytes).collect();
            ids.sort();
            h.update(b"S");
            run(&mut h, role.as_bytes());
            h.update(&(ids.len() as u64).to_le_bytes());
            for id in ids {
                h.update(&id);
            }
        }
        let mut code: Vec<(&String, Vec<u8>, &Vec<CodePatch>)> =
            self.code.iter().map(|((role, id), patches)| (role, id_bytes(id), patches)).collect();
        code.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        for (role, id, patches) in code {
            h.update(b"C");
            run(&mut h, role.as_bytes());
            h.update(&id);
            h.update(&(patches.len() as u64).to_le_bytes());
            for p in patches {
                h.update(&p.offset.to_le_bytes());
                run(&mut h, &p.expect);
                run(&mut h, &p.replace);
            }
        }
        *h.finalize().as_bytes()
    }

    /// The roles under family `family` (`"pass."`) and their shaders.
    pub fn family<'a>(&'a self, family: &'a str) -> impl Iterator<Item = (&'a str, &'a [ShaderId])> + 'a {
        self.shaders.iter().filter(move |(role, _)| role.starts_with(family)).map(|(role, ids)| (role.as_str(), ids.as_slice()))
    }

    /// Patch group `group`'s sites, as read.
    pub fn group(&self, group: &str) -> Result<&[Patch], Refused> {
        if let Some(why) = self.refused.get(group) {
            return Err(Refused::Entry(format!("patch group {group}: {why}")));
        }
        self.groups.get(group).map(Vec::as_slice).ok_or_else(|| Refused::Missing(format!("patch group {group}")))
    }

    /// The bytes to write for patch group `group` with `values`, as runs
    /// (offset, bytes), if every site's stock bytes are there: `read` gives
    /// the `len` bytes of the image at an offset (`None` if they cannot be
    /// read). All or nothing: one site that differs, or one value not
    /// given, refuses the group, and nothing of it is to be written.
    pub fn writes(&self, group: &str, values: &Values, read: impl Fn(u64, usize) -> Option<Vec<u8>>) -> Result<Vec<(u64, Vec<u8>)>, Refused> {
        let sites = self.group(group)?;
        for site in sites {
            let there = read(site.offset, site.stock_len);
            let same = there.is_some_and(|bytes| match &site.stock {
                Stock::Hash(h) => blake3::hash(&bytes).as_bytes() == h,
                Stock::Exact(x) => &bytes == x,
            });
            if !same {
                return Err(Refused::Stock { group: group.to_string(), offset: site.offset });
            }
        }
        let mut runs = Vec::new();
        for site in sites {
            let mut run: Option<(u64, Vec<u8>)> = None;
            let mut i = 0;
            while i < site.replace.len() {
                let at = site.offset + i as u64;
                let bytes: Vec<u8> = match &site.replace[i] {
                    Piece::Keep => {
                        runs.extend(run.take());
                        i += 1;
                        continue;
                    }
                    Piece::Byte(b) => vec![*b],
                    Piece::Value(name, width) => {
                        let v = values.0.get(name).ok_or_else(|| Refused::Value { group: group.to_string(), value: (*name).to_string() })?;
                        debug_assert_eq!(v.len(), width.len());
                        v.clone()
                    }
                };
                match &mut run {
                    Some((_, r)) => r.extend_from_slice(&bytes),
                    None => run = Some((at, bytes.clone())),
                }
                i += bytes.len();
            }
            runs.extend(run);
        }
        Ok(runs)
    }

    /// Place `name` ([[place]]): an offset of the executable's image, or a
    /// number, read while running, never written.
    pub fn place(&self, name: &str) -> Option<u64> {
        self.places.get(name).copied()
    }

    /// Whether the profile has patch group `group` (checked or not).
    pub fn has_group(&self, group: &str) -> bool {
        self.groups.contains_key(group)
    }

    /// Table `name`'s bytes, if its file is there and hashes as the profile
    /// says.
    pub fn table(&self, name: &str) -> Result<Vec<u8>, Refused> {
        let (path, hash) = self.tables.get(name).ok_or_else(|| Refused::Missing(format!("table {name}")))?;
        let bytes = std::fs::read(path).map_err(|e| Refused::Table(format!("{name}: {} ({e})", path.display())))?;
        if blake3::hash(&bytes).as_bytes() != hash {
            return Err(Refused::Table(format!("{name}: {} does not hash as the profile says", path.display())));
        }
        Ok(bytes)
    }
}

/// Where a profile for the executable hashing to `executable` is looked for,
/// in order: `VICTORY_TITLE_PROFILE_DIR`; the executable's folder `exe_dir`; the
/// player's data folder (`%LOCALAPPDATA%\foxhound\profiles\<hash>`).
pub fn places(exe_dir: Option<&Path>, executable: &[u8; 32]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(dir) = std::env::var_os("VICTORY_TITLE_PROFILE_DIR") {
        out.push(PathBuf::from(dir));
    }
    if let Some(dir) = exe_dir {
        out.push(dir.to_path_buf());
    }
    if let Some(base) = std::env::var_os("LOCALAPPDATA") {
        out.push(PathBuf::from(base).join("foxhound").join("profiles").join(hex_of(executable)));
    }
    out
}

/// The first profile among [`places`] that is for `executable`. A profile
/// found for another executable, or unreadable, is said and passed by.
pub fn find(exe_dir: Option<&Path>, executable: &[u8; 32]) -> Option<Profile> {
    for dir in places(exe_dir, executable) {
        let path = dir.join(FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "a title profile is there but could not be read: passed by");
                continue;
            }
        };
        match Profile::parse(&text, &dir, executable) {
            Ok(profile) => {
                tracing::info!(
                    path = %path.display(),
                    groups = profile.groups.len(),
                    shaders = profile.shaders.values().map(Vec::len).sum::<usize>(),
                    tables = profile.tables.len(),
                    "a title profile is read"
                );
                return Some(profile);
            }
            Err(why) => tracing::warn!(path = %path.display(), "{why}"),
        }
    }
    tracing::info!("no title profile for this executable: the engine runs without one");
    None
}

static PROFILE: OnceLock<Option<Profile>> = OnceLock::new();

/// Sets the run's profile (once, at start, before the title runs).
pub fn install(profile: Option<Profile>) {
    let _ = PROFILE.set(profile);
}

/// Whether a title profile is there for an executable (the launcher's line).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// One for it, in this folder.
    Loaded(PathBuf),
    /// Only one for another version of the executable (another hash), in this folder.
    OtherVersion(PathBuf),
    /// One there that could not be read or was refused otherwise: where, and why.
    Refused(PathBuf, String),
    /// None.
    NotLoaded,
}

/// [`Status`] of the profiles among [`places`] for `executable`, as [`find`]
/// would take them: the first for it wins; else the first refused one says why.
pub fn status(exe_dir: Option<&Path>, executable: &[u8; 32]) -> Status {
    let mut other = None;
    for dir in places(exe_dir, executable) {
        let Ok(text) = std::fs::read_to_string(dir.join(FILE)) else {
            continue;
        };
        match Profile::parse(&text, &dir, executable) {
            Ok(_) => return Status::Loaded(dir),
            Err(Refused::Image { .. }) => {
                other.get_or_insert(Status::OtherVersion(dir));
            }
            Err(e) => {
                other.get_or_insert(Status::Refused(dir, e.to_string()));
            }
        }
    }
    other.unwrap_or(Status::NotLoaded)
}

/// Installs the profile at `chosen` (a `profile.toml`) for `executable`: it
/// is read and checked against the executable first (another version, or a
/// malformed profile, is refused and nothing is copied), then it and its
/// table files are copied into `into` (the third of [`places`]). The folder
/// it went to.
pub fn install_file(chosen: &Path, executable: &[u8; 32], into: &Path) -> Result<PathBuf, Refused> {
    let text = std::fs::read_to_string(chosen).map_err(|e| Refused::Unreadable(format!("{}: {e}", chosen.display())))?;
    let from = chosen.parent().unwrap_or(Path::new("."));
    let profile = Profile::parse(&text, from, executable)?;
    for name in profile.tables.keys() {
        profile.table(name)?;
    }
    std::fs::create_dir_all(into).map_err(|e| Refused::Unreadable(format!("{}: {e}", into.display())))?;
    for (path, _) in profile.tables.values() {
        let name = path.file_name().ok_or_else(|| Refused::Table(path.display().to_string()))?;
        std::fs::copy(path, into.join(name)).map_err(|e| Refused::Table(format!("{}: {e}", path.display())))?;
    }
    std::fs::write(into.join(FILE), text).map_err(|e| Refused::Unreadable(format!("{}: {e}", into.display())))?;
    Ok(into.to_path_buf())
}

/// The run's profile, if one was found.
pub fn get() -> Option<&'static Profile> {
    PROFILE.get().and_then(Option::as_ref)
}

/// The run's profile's [`Profile::translation_key`], or `None` without a
/// profile: the shader cache's key takes it in, so that translations made
/// under a profile are not served without it, and the other way round.
pub fn translation_key() -> Option<[u8; 32]> {
    get().map(Profile::translation_key)
}

/// The shaders of `role` in the run's profile (none without one).
pub fn shaders(role: &str) -> &'static [ShaderId] {
    get().map_or(&[], |p| p.shaders(role))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A made-up executable: some bytes the tests write themselves.
    fn image() -> (Vec<u8>, [u8; 32]) {
        let bytes: Vec<u8> = (0..4096u32).map(|i| (i * 7 + 3) as u8).collect();
        let hash = *blake3::hash(&bytes).as_bytes();
        (bytes, hash)
    }

    fn profile_text(image: &[u8; 32], stock_at_16: &[u8; 32], table_hash: &[u8; 32]) -> String {
        format!(
            r#"
format = 1
[image]
blake3 = "{}"
[[patch]]
group = "wide"
offset = 16
stock_blake3 = "{}"
replace = "90909090"
[[shader]]
role = "bake"
hash = "0123456789abcdef"
[[shader]]
role = "ambient.depth"
name_len = 12
name_fnv = "cbf29ce484222325"
[[shader]]
role = "pass.4"
hash = "00000000000000ff"
[[shader]]
role = "not_a_role"
hash = "1111111111111111"
[[table]]
name = "blocks"
file = "blocks.bin"
blake3 = "{}"
"#,
            hex_of(image),
            hex_of(stock_at_16),
            hex_of(table_hash)
        )
    }

    fn setup() -> (tempfile::TempDir, Vec<u8>, [u8; 32], String) {
        let dir = tempfile::tempdir().unwrap();
        let (bytes, hash) = image();
        let stock = *blake3::hash(&bytes[16..20]).as_bytes();
        let table = b"made-up table";
        std::fs::write(dir.path().join("blocks.bin"), table).unwrap();
        let text = profile_text(&hash, &stock, blake3::hash(table).as_bytes());
        (dir, bytes, hash, text)
    }

    #[test]
    fn a_profile_is_read_with_its_shaders_groups_and_tables() {
        let (dir, bytes, hash, text) = setup();
        let p = Profile::parse(&text, dir.path(), &hash).unwrap();
        assert!(p.plays(ShaderId::Hash(0x0123_4567_89ab_cdef), "bake"));
        assert_eq!(p.shaders("ambient.depth"), &[ShaderId::Name { len: 12, fnv: 0xcbf2_9ce4_8422_2325 }]);
        assert_eq!(p.family("pass.").count(), 1);
        // A role the engine does not know is left out, not an error.
        assert!(p.shaders("not_a_role").is_empty());
        let read = |at: u64, len: usize| bytes.get(at as usize..at as usize + len).map(<[u8]>::to_vec);
        assert_eq!(p.writes("wide", &Values::default(), read).unwrap(), vec![(16, vec![0x90; 4])]);
        assert_eq!(p.table("blocks").unwrap(), b"made-up table");
    }

    #[test]
    fn a_profile_for_another_executable_is_refused_whole() {
        let (dir, _, _, text) = setup();
        let other = [7u8; 32];
        assert!(matches!(Profile::parse(&text, dir.path(), &other), Err(Refused::Image { .. })));
    }

    #[test]
    fn another_format_is_refused() {
        let (dir, _, hash, text) = setup();
        let text = text.replacen("format = 1", "format = 2", 1);
        assert_eq!(Profile::parse(&text, dir.path(), &hash).unwrap_err(), Refused::Format(2));
    }

    #[test]
    fn a_group_whose_stock_bytes_differ_is_refused_whole() {
        let (dir, mut bytes, hash, text) = setup();
        let p = Profile::parse(&text, dir.path(), &hash).unwrap();
        bytes[17] ^= 1;
        let read = |at: u64, len: usize| bytes.get(at as usize..at as usize + len).map(<[u8]>::to_vec);
        assert_eq!(p.writes("wide", &Values::default(), read).unwrap_err(), Refused::Stock { group: "wide".into(), offset: 16 });
        // Bytes that cannot be read are a difference too.
        assert!(p.writes("wide", &Values::default(), |_, _| None).is_err());
        assert!(matches!(p.writes("absent", &Values::default(), |_, _| None), Err(Refused::Missing(_))));
    }

    #[test]
    fn a_table_that_does_not_hash_as_said_is_refused() {
        let (dir, _, hash, text) = setup();
        let p = Profile::parse(&text, dir.path(), &hash).unwrap();
        std::fs::write(dir.path().join("blocks.bin"), b"other bytes").unwrap();
        assert!(matches!(p.table("blocks"), Err(Refused::Table(_))));
        std::fs::remove_file(dir.path().join("blocks.bin")).unwrap();
        assert!(matches!(p.table("blocks"), Err(Refused::Table(_))));
        assert!(matches!(p.table("absent"), Err(Refused::Missing(_))));
    }

    #[test]
    fn malformed_entries_are_refused() {
        let (dir, _, hash, text) = setup();
        let short = text.replacen("0123456789abcdef", "0123", 1);
        assert!(matches!(Profile::parse(&short, dir.path(), &hash), Err(Refused::Entry(_))));
        let outside = text.replacen("blocks.bin", "../blocks.bin", 1);
        assert!(matches!(Profile::parse(&outside, dir.path(), &hash), Err(Refused::Entry(_))));
        let unknown_key = text.replacen("format = 1", "format = 1\nsurprise = 3", 1);
        assert!(matches!(Profile::parse(&unknown_key, dir.path(), &hash), Err(Refused::Unreadable(_))));
    }

    #[test]
    fn digests_and_code_patches_are_read() {
        let (dir, _, hash, text) = setup();
        let text = format!(
            "{text}\n[[shader]]\nrole = \"wave_wide\"\ndigest = \"00112233445566778899aabbccddeeff\"\n\
             [[code_patch]]\nrole = \"tiled_light_writers\"\ndigest = \"00112233445566778899aabbccddeeff\"\n\
             offset = 64\nexpect = \"01020304\"\nreplace = \"05060708\"\n"
        );
        let p = Profile::parse(&text, dir.path(), &hash).unwrap();
        let id = ShaderId::Digest([0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);
        assert!(p.plays(id, "wave_wide"));
        assert_eq!(p.code_patches("tiled_light_writers", id), &[CodePatch { offset: 64, expect: vec![1, 2, 3, 4], replace: vec![5, 6, 7, 8] }]);
        // The translation key changes with what decides translations.
        let plain = Profile::parse(&setup().3, dir.path(), &hash).unwrap();
        assert_ne!(p.translation_key(), plain.translation_key());
        // Expect and replace of different lengths refuse the profile.
        let uneven = text.replacen("replace = \"05060708\"", "replace = \"0506\"", 1);
        assert!(matches!(Profile::parse(&uneven, dir.path(), &hash), Err(Refused::Entry(_))));
    }

    #[test]
    fn templates_keep_bytes_and_take_the_engines_values() {
        let (dir, bytes, hash, text) = setup();
        let stock = hex_of(blake3::hash(&bytes[32..48]).as_bytes());
        let text = format!(
            "{text}\n[[patch]]\ngroup = \"out\"\noffset = 32\nstock_len = 16\nstock_blake3 = \"{stock}\"\nreplace = \"b8 {{rate:u32}} .. .. {{scene_scale:f32}} {{upscaler_mode:u8}}\"\n\n[[patch]]\ngroup = \"out\"\noffset = 64\nstock = \"{}\"\nreplace = \"....ff\"\n\n[[place]]\nname = \"frame_time\"\noffset = 0x40\n",
            hex_of(&bytes[64..68])
        );
        let p = Profile::parse(&text, dir.path(), &hash).unwrap();
        let read = |at: u64, len: usize| bytes.get(at as usize..at as usize + len).map(<[u8]>::to_vec);
        let values = Values::default().u32("rate", 60).f32("scene_scale", 0.5).u8("upscaler_mode", 3);
        let mut want = vec![0xb8];
        want.extend_from_slice(&60u32.to_le_bytes());
        let mut second = 0.5f32.to_le_bytes().to_vec();
        second.push(3);
        assert_eq!(p.writes("out", &values, read).unwrap(), vec![(32, want), (39, second), (66, vec![0xff])]);
        // A value not given: refused, nothing written.
        assert!(matches!(p.writes("out", &Values::default().u32("rate", 60), read), Err(Refused::Value { .. })));
        assert_eq!(p.place("frame_time"), Some(0x40));
    }

    #[test]
    fn a_value_the_engine_does_not_fill_in_refuses_the_group_only() {
        let (dir, _, hash, text) = setup();
        let stock = "0".repeat(64);
        let text = format!("{text}\n[[patch]]\ngroup = \"newer\"\noffset = 80\nstock_blake3 = \"{stock}\"\nreplace = \"{{gamma:f32}}\"\n");
        let p = Profile::parse(&text, dir.path(), &hash).unwrap();
        assert!(matches!(p.group("newer"), Err(Refused::Entry(_))));
        assert!(p.group("wide").is_ok());
        // A width other than the value's own refuses the profile.
        let bad = text.replace("{gamma:f32}", "{rate:f32}");
        assert!(matches!(Profile::parse(&bad, dir.path(), &hash), Err(Refused::Entry(_))));
    }

    #[test]
    fn a_profile_is_installed_only_for_its_executable() {
        let (dir, _, hash, text) = setup();
        let chosen = dir.path().join(FILE);
        std::fs::write(&chosen, &text).unwrap();
        let into = tempfile::tempdir().unwrap();
        let target = into.path().join("profiles");
        // Another version: refused, nothing copied.
        let other = [7u8; 32];
        assert!(matches!(install_file(&chosen, &other, &target), Err(Refused::Image { .. })));
        assert!(!target.exists());
        // Its own: the profile and its table go over, and it is then found there.
        assert_eq!(install_file(&chosen, &hash, &target).unwrap(), target);
        assert!(target.join(FILE).exists() && target.join("blocks.bin").exists());
        assert_eq!(status(Some(&target), &hash), Status::Loaded(target.clone()));
        assert_eq!(status(Some(&target), &other), Status::OtherVersion(target.clone()));
        let empty = tempfile::tempdir().unwrap();
        if std::env::var_os("VICTORY_TITLE_PROFILE_DIR").is_none() {
            assert!(matches!(status(Some(empty.path()), &[9u8; 32]), Status::NotLoaded | Status::OtherVersion(_) | Status::Refused(..)));
        }
    }

    #[test]
    fn a_newer_format_with_new_keys_is_said_as_such() {
        let (dir, _, hash, text) = setup();
        let text = text.replacen("format = 1", "format = 2\nnew_key = true", 1);
        assert_eq!(Profile::parse(&text, dir.path(), &hash).unwrap_err(), Refused::Format(2));
    }

    #[test]
    fn overlapping_patch_sites_are_refused() {
        let (dir, _, hash, text) = setup();
        let stock = "0".repeat(64);
        let text = format!("{text}\n[[patch]]\ngroup = \"other\"\noffset = 18\nstock_blake3 = \"{stock}\"\nreplace = \"9090\"\n");
        assert!(matches!(Profile::parse(&text, dir.path(), &hash), Err(Refused::Entry(_))));
    }

    #[test]
    fn a_table_file_must_be_a_plain_name() {
        let (dir, _, hash, text) = setup();
        for name in ["C:blocks.bin", "blocks.bin:stream", "sub/blocks.bin"] {
            let bad = text.replacen("file = \"blocks.bin\"", &format!("file = \"{name}\""), 1);
            assert!(matches!(Profile::parse(&bad, dir.path(), &hash), Err(Refused::Entry(_))), "{name}");
        }
    }

    #[test]
    fn the_translation_key_follows_only_what_decides_translations() {
        let (dir, _, hash, text) = setup();
        let base = Profile::parse(&text, dir.path(), &hash).unwrap().translation_key();
        // Another bake shader (not a translator's role): the same key.
        let more_bake = format!("{text}\n[[shader]]\nrole = \"bake\"\nhash = \"fedcba9876543210\"\n");
        assert_eq!(Profile::parse(&more_bake, dir.path(), &hash).unwrap().translation_key(), base);
        // A shader of a translator's role: another key.
        let wide = format!("{text}\n[[shader]]\nrole = \"wave_wide\"\nhash = \"fedcba9876543210\"\n");
        assert_ne!(Profile::parse(&wide, dir.path(), &hash).unwrap().translation_key(), base);
    }

    #[test]
    fn roles_are_known_by_name_or_family() {
        assert!(known_role("bake"));
        assert!(known_role("water.light"));
        assert!(!known_role("water."));
        assert!(!known_role("bakery"));
        assert!(!known_role("ambient"));
    }

    #[test]
    fn a_profile_is_found_in_the_first_place_that_has_one_for_this_executable() {
        let (dir, _, hash, text) = setup();
        std::fs::write(dir.path().join(FILE), &text).unwrap();
        let other = tempfile::tempdir().unwrap();
        // One for another executable in the first place is passed by.
        std::fs::write(other.path().join(FILE), text.replace(&hex_of(&hash), &hex_of(&[9u8; 32]))).unwrap();
        // (The environment's place is not used here: only the folder given.)
        assert!(find(Some(other.path()), &hash).is_none() || std::env::var_os("VICTORY_TITLE_PROFILE_DIR").is_some());
        assert!(find(Some(dir.path()), &hash).is_some());
    }
}
