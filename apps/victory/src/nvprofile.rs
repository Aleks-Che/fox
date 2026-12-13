//! `victory nv-profile`: NVIDIA's shader heap for the game, through the driver's own profiles.
//!
//! Ported from Darner (`nvprofile.rs`, GPL-3.0-or-later). The driver keeps the compiled code
//! of every pipeline in a heap of 512 MiB by default. Setting `0x001ABC0F` to 1024 or 2048 MiB
//! is the first recommended fix for `0x887A0005` (`-2005270523`) Device Lost crashes after the
//! loading screen on NVIDIA, without needing NVIDIA Profile Inspector manually: `--mb 1024`
//! for 8-10 GB cards, `--mb 2048` for 16 GB+. Showing the current value needs no Administrator;
//! `--mb` and `--remove` write the driver's settings and need an administrator prompt.

use std::ffi::{c_char, c_void};

use anyhow::{Result, bail};

/// The driver setting: the size of the shader heap, in bytes (a DWORD).
pub const SHADER_HEAP_SETTING: u32 = 0x001A_BC0F;
/// Our profile's name.
pub const PROFILE: &str = "VIctory (shader heap)";
/// The sizes offered, MiB.
pub const SIZES_MB: [u32; 2] = [1024, 2048];

const UNICODE_LEN: usize = 2048;
type Unicode = [u16; UNICODE_LEN];

const OK: i32 = 0;
const SETTING_NOT_FOUND: i32 = -160;
const PROFILE_NOT_FOUND: i32 = -163;
const EXECUTABLE_NOT_FOUND: i32 = -166;
const INVALID_USER_PRIVILEGE: i32 = -137;

/// `LOAD_LIBRARY_SEARCH_SYSTEM32`: only the system directory is searched for `nvapi64.dll`.
const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;

// Declared directly, as `main.rs` declares `LoadLibraryW` for the mod loader: the app's
// `windows-sys` features do not name `Win32_System_LibraryLoader`.
unsafe extern "system" {
    fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
}

/// What a refused write of the driver's settings says to the user: NvAPI answers
/// [`INVALID_USER_PRIVILEGE`] outside an administrator prompt, and depending on the driver
/// it does so already at the first write (setting, profile, application), not only when
/// the session is saved.
fn write_failed(call: &str, status: i32) -> anyhow::Error {
    if status == INVALID_USER_PRIVILEGE {
        anyhow::anyhow!(
            "{call}: the driver refused the change ({status}): run this from an administrator prompt (right-click Terminal or PowerShell, Run as administrator)"
        )
    } else {
        anyhow::anyhow!("{call} failed ({status})")
    }
}

const fn version<T>(v: u32) -> u32 {
    size_of::<T>() as u32 | (v << 16)
}

#[repr(C)]
struct Profile {
    version: u32,
    name: Unicode,
    gpu_support: u32,
    is_predefined: u32,
    num_apps: u32,
    num_settings: u32,
}

#[repr(C)]
struct Application {
    version: u32,
    is_predefined: u32,
    app_name: Unicode,
    friendly_name: Unicode,
    launcher: Unicode,
}

#[repr(C)]
struct Setting {
    version: u32,
    name: Unicode,
    id: u32,
    kind: u32,
    location: u32,
    is_current_predefined: u32,
    is_predefined_valid: u32,
    predefined: [u8; 4100],
    current: [u8; 4100],
}

const _: () = assert!(size_of::<Profile>() == 4116);
const _: () = assert!(size_of::<Application>() == 12296);
const _: () = assert!(size_of::<Setting>() == 12320);

fn unicode(s: &str) -> Box<Unicode> {
    let mut out = Box::new([0u16; UNICODE_LEN]);
    for (slot, unit) in out.iter_mut().take(UNICODE_LEN - 1).zip(s.encode_utf16()) {
        *slot = unit;
    }
    out
}

fn from_unicode(s: &Unicode) -> String {
    let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf16_lossy(&s[..end])
}

fn zeroed<T>() -> Box<T> {
    // SAFETY: every structure here is plain integers and arrays of them; all zero is valid.
    unsafe { Box::new(std::mem::zeroed()) }
}

/// The heap size in bytes `--mb` asks for; only [`SIZES_MB`] are offered.
fn checked_bytes(mb: u32) -> Result<u32> {
    if !SIZES_MB.contains(&mb) {
        bail!("--mb {mb}: use 1024 or 2048");
    }
    Ok(mb << 20)
}

/// The real executable's name, for the driver profile's application list.
pub fn own_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "victory.exe".to_owned())
}

/// `victory.exe`, the running executable and any `--exe` names: trimmed to a file name,
/// given an `.exe` suffix if missing, deduplicated case-insensitively.
pub fn exe_names(own: Option<&str>, extra: &[String]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let candidates = std::iter::once("victory.exe")
        .chain(own)
        .chain(extra.iter().map(String::as_str));
    for name in candidates {
        let name = name.rsplit(['\\', '/']).next().unwrap_or(name).trim();
        if name.is_empty() {
            continue;
        }
        let name = if name.to_ascii_lowercase().ends_with(".exe") {
            name.to_owned()
        } else {
            format!("{name}.exe")
        };
        if !names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
            names.push(name);
        }
    }
    names
}

type Session = *mut c_void;
type Handle = *mut c_void;

type QueryInterfaceFn = unsafe extern "C" fn(u32) -> *mut c_void;
type InitializeFn = unsafe extern "C" fn() -> i32;
type CreateSessionFn = unsafe extern "C" fn(*mut Session) -> i32;
type DestroySessionFn = unsafe extern "C" fn(Session) -> i32;
type LoadSettingsFn = unsafe extern "C" fn(Session) -> i32;
type SaveSettingsFn = unsafe extern "C" fn(Session) -> i32;
type FindProfileFn = unsafe extern "C" fn(Session, *const u16, *mut Handle) -> i32;
type CreateProfileFn = unsafe extern "C" fn(Session, *mut Profile, *mut Handle) -> i32;
type DeleteProfileFn = unsafe extern "C" fn(Session, Handle) -> i32;
type CreateApplicationFn = unsafe extern "C" fn(Session, Handle, *mut Application) -> i32;
type FindApplicationFn =
    unsafe extern "C" fn(Session, *const u16, *mut Handle, *mut Application) -> i32;
type SetSettingFn = unsafe extern "C" fn(Session, Handle, *mut Setting) -> i32;
type GetSettingFn = unsafe extern "C" fn(Session, Handle, u32, *mut Setting) -> i32;
type GetProfileInfoFn = unsafe extern "C" fn(Session, Handle, *mut Profile) -> i32;

struct Api {
    create_session: CreateSessionFn,
    destroy_session: DestroySessionFn,
    load_settings: LoadSettingsFn,
    save_settings: SaveSettingsFn,
    find_profile: FindProfileFn,
    create_profile: CreateProfileFn,
    delete_profile: DeleteProfileFn,
    create_application: CreateApplicationFn,
    find_application: FindApplicationFn,
    set_setting: SetSettingFn,
    get_setting: GetSettingFn,
    get_profile_info: GetProfileInfoFn,
}

/// Distinguishes a host without an active NVIDIA driver (`NotNvidia` -> `--check`
/// exit code `3`) from an unexpected NVAPI / DRS failure (`Failed` -> exit code `1`).
enum OpenError {
    NotNvidia(String),
    Failed(anyhow::Error),
}

impl OpenError {
    fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::NotNvidia(msg) => anyhow::anyhow!("{msg}"),
            Self::Failed(err) => err,
        }
    }
}

impl Api {
    fn load() -> std::result::Result<Self, OpenError> {
        // SAFETY: `LoadLibraryExW` with a NUL-terminated wide name and the System32-only
        // search flag; `GetProcAddress` with a NUL-terminated ASCII name. Every function
        // pointer is null-checked before it is transmuted to the exact signature the
        // function's `nvapi.h` entry publishes. The module stays loaded for the process.
        unsafe {
            let name: Vec<u16> = "nvapi64.dll\0".encode_utf16().collect();
            let module = LoadLibraryExW(
                name.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            );
            if module.is_null() {
                return Err(OpenError::NotNvidia(
                    "nvapi64.dll is not on this PC: no NVIDIA driver, nothing to do".to_owned(),
                ));
            }
            let query = GetProcAddress(module, c"nvapi_QueryInterface".as_ptr());
            if query.is_null() {
                return Err(OpenError::Failed(anyhow::anyhow!(
                    "nvapi64.dll has no nvapi_QueryInterface"
                )));
            }
            let query: QueryInterfaceFn = std::mem::transmute(query);
            let get = |id: u32, what: &str| -> std::result::Result<*mut c_void, OpenError> {
                let f = query(id);
                if f.is_null() {
                    Err(OpenError::Failed(anyhow::anyhow!(
                        "this NVIDIA driver does not give {what}"
                    )))
                } else {
                    Ok(f)
                }
            };
            let initialize: InitializeFn =
                std::mem::transmute(get(0x0150_E828, "NvAPI_Initialize")?);
            let status = initialize();
            if status != OK {
                return Err(OpenError::NotNvidia(format!(
                    "NvAPI_Initialize failed ({status}): no NVIDIA card in use?"
                )));
            }
            Ok(Self {
                create_session: std::mem::transmute::<*mut c_void, CreateSessionFn>(get(
                    0x0694_D52E,
                    "NvAPI_DRS_CreateSession",
                )?),
                destroy_session: std::mem::transmute::<*mut c_void, DestroySessionFn>(get(
                    0xDAD9_CFF8,
                    "NvAPI_DRS_DestroySession",
                )?),
                load_settings: std::mem::transmute::<*mut c_void, LoadSettingsFn>(get(
                    0x375D_BD6B,
                    "NvAPI_DRS_LoadSettings",
                )?),
                save_settings: std::mem::transmute::<*mut c_void, SaveSettingsFn>(get(
                    0xFCBC_7E14,
                    "NvAPI_DRS_SaveSettings",
                )?),
                find_profile: std::mem::transmute::<*mut c_void, FindProfileFn>(get(
                    0x7E4A_9A0B,
                    "NvAPI_DRS_FindProfileByName",
                )?),
                create_profile: std::mem::transmute::<*mut c_void, CreateProfileFn>(get(
                    0xCC17_6068,
                    "NvAPI_DRS_CreateProfile",
                )?),
                delete_profile: std::mem::transmute::<*mut c_void, DeleteProfileFn>(get(
                    0x1709_3206,
                    "NvAPI_DRS_DeleteProfile",
                )?),
                create_application: std::mem::transmute::<*mut c_void, CreateApplicationFn>(get(
                    0x4347_A9DE,
                    "NvAPI_DRS_CreateApplication",
                )?),
                find_application: std::mem::transmute::<*mut c_void, FindApplicationFn>(get(
                    0xEEE5_66B2,
                    "NvAPI_DRS_FindApplicationByName",
                )?),
                set_setting: std::mem::transmute::<*mut c_void, SetSettingFn>(get(
                    0x577D_D202,
                    "NvAPI_DRS_SetSetting",
                )?),
                get_setting: std::mem::transmute::<*mut c_void, GetSettingFn>(get(
                    0x73BF_8338,
                    "NvAPI_DRS_GetSetting",
                )?),
                get_profile_info: std::mem::transmute::<*mut c_void, GetProfileInfoFn>(get(
                    0x61CD_6FD6,
                    "NvAPI_DRS_GetProfileInfo",
                )?),
            })
        }
    }
}

struct Drs {
    api: Api,
    session: Session,
}

impl Drs {
    fn open_checked() -> std::result::Result<Self, OpenError> {
        let api = Api::load()?;
        let mut session: Session = std::ptr::null_mut();
        // SAFETY: `session` is a valid out-parameter; on success it holds a live DRS
        // session, which `Drop` destroys.
        let status = unsafe { (api.create_session)(&mut session) };
        if status != OK {
            return Err(OpenError::Failed(anyhow::anyhow!(
                "NvAPI_DRS_CreateSession failed ({status})"
            )));
        }
        let drs = Self { api, session };
        // SAFETY: `drs.session` is the live session `CreateSession` returned.
        let status = unsafe { (drs.api.load_settings)(drs.session) };
        if status != OK {
            return Err(OpenError::Failed(anyhow::anyhow!(
                "NvAPI_DRS_LoadSettings failed ({status})"
            )));
        }
        Ok(drs)
    }

    fn open() -> Result<Self> {
        Self::open_checked().map_err(OpenError::into_anyhow)
    }

    fn find_profile(&self, name: &str) -> Result<Option<Handle>> {
        let name = unicode(name);
        let mut handle: Handle = std::ptr::null_mut();
        // SAFETY: `name` is a NUL-terminated wide buffer that outlives the call; `handle`
        // is a valid out-parameter.
        match unsafe { (self.api.find_profile)(self.session, name.as_ptr(), &mut handle) } {
            OK => Ok(Some(handle)),
            PROFILE_NOT_FOUND => Ok(None),
            status => bail!("NvAPI_DRS_FindProfileByName failed ({status})"),
        }
    }

    fn profile_of(&self, exe: &str) -> Result<Option<(Handle, String)>> {
        let name = unicode(exe);
        let mut handle: Handle = std::ptr::null_mut();
        let mut app = zeroed::<Application>();
        app.version = version::<Application>(1);
        // SAFETY: `name` is NUL-terminated; `handle` and `app` are valid out-parameters
        // of the size and version `FindApplicationByName` expects.
        match unsafe {
            (self.api.find_application)(self.session, name.as_ptr(), &mut handle, &mut *app)
        } {
            OK => Ok(Some((handle, self.profile_name(handle)?))),
            EXECUTABLE_NOT_FOUND => Ok(None),
            status => bail!("NvAPI_DRS_FindApplicationByName({exe}) failed ({status})"),
        }
    }

    fn profile_name(&self, handle: Handle) -> Result<String> {
        let mut info = zeroed::<Profile>();
        info.version = version::<Profile>(1);
        // SAFETY: `handle` came from a successful find/create; `info` is a valid
        // out-parameter of the size and version `GetProfileInfo` expects.
        let status = unsafe { (self.api.get_profile_info)(self.session, handle, &mut *info) };
        if status != OK {
            bail!("NvAPI_DRS_GetProfileInfo failed ({status})");
        }
        Ok(from_unicode(&info.name))
    }

    fn heap(&self, profile: Handle) -> Result<Option<u32>> {
        let mut setting = zeroed::<Setting>();
        setting.version = version::<Setting>(1);
        // SAFETY: `profile` is a live profile handle; `setting` is a valid out-parameter
        // of the size and version `GetSetting` expects.
        match unsafe {
            (self.api.get_setting)(self.session, profile, SHADER_HEAP_SETTING, &mut *setting)
        } {
            OK => Ok(Some(u32::from_le_bytes(
                setting.current[..4].try_into().expect("4 bytes"),
            ))),
            SETTING_NOT_FOUND => Ok(None),
            status => bail!("NvAPI_DRS_GetSetting failed ({status})"),
        }
    }

    fn set_heap(&self, profile: Handle, bytes: u32) -> Result<()> {
        let mut setting = zeroed::<Setting>();
        setting.version = version::<Setting>(1);
        setting.id = SHADER_HEAP_SETTING;
        setting.kind = 0; // NVDRS_DWORD_TYPE
        setting.current[..4].copy_from_slice(&bytes.to_le_bytes());
        // SAFETY: `profile` is a live profile handle; `setting` is fully initialised with
        // the version, id, kind and DWORD value `SetSetting` expects.
        let status = unsafe { (self.api.set_setting)(self.session, profile, &mut *setting) };
        if status != OK {
            return Err(write_failed("NvAPI_DRS_SetSetting", status));
        }
        Ok(())
    }

    fn create_profile(&self, name: &str) -> Result<Handle> {
        let mut profile = zeroed::<Profile>();
        profile.version = version::<Profile>(1);
        profile.name = *unicode(name);
        let mut handle: Handle = std::ptr::null_mut();
        // SAFETY: `profile` is initialised with the version and name `CreateProfile`
        // expects; `handle` is a valid out-parameter.
        let status = unsafe { (self.api.create_profile)(self.session, &mut *profile, &mut handle) };
        if status != OK {
            return Err(write_failed("NvAPI_DRS_CreateProfile", status));
        }
        Ok(handle)
    }

    fn add_app(&self, profile: Handle, exe: &str) -> Result<()> {
        let mut app = zeroed::<Application>();
        app.version = version::<Application>(1);
        app.app_name = *unicode(exe);
        app.friendly_name = *unicode(exe);
        // SAFETY: `profile` is a live profile handle; `app` is initialised with the
        // version and names `CreateApplication` expects.
        let status = unsafe { (self.api.create_application)(self.session, profile, &mut *app) };
        if status != OK {
            let call = format!("NvAPI_DRS_CreateApplication({exe})");
            return Err(write_failed(&call, status));
        }
        Ok(())
    }

    fn delete_profile(&self, profile: Handle) -> Result<()> {
        // SAFETY: `profile` is a live profile handle from `find_profile`.
        let status = unsafe { (self.api.delete_profile)(self.session, profile) };
        if status != OK {
            return Err(write_failed("NvAPI_DRS_DeleteProfile", status));
        }
        Ok(())
    }

    fn save(&self) -> Result<()> {
        // SAFETY: `self.session` is the live session `CreateSession` returned.
        match unsafe { (self.api.save_settings)(self.session) } {
            OK => Ok(()),
            status => Err(write_failed("NvAPI_DRS_SaveSettings", status)),
        }
    }
}

impl Drop for Drs {
    fn drop(&mut self) {
        // SAFETY: `self.session` is the live session `CreateSession` returned; nothing
        // uses it after this.
        unsafe { (self.api.destroy_session)(self.session) };
    }
}

fn describe(value: Option<u32>) -> String {
    match value {
        Some(bytes) => format!("{} MiB (0x{bytes:08X})", bytes >> 20),
        None => "not set (the driver's 512 MiB)".to_owned(),
    }
}

/// Show each executable's current profile and shader heap. Read-only: no Administrator.
pub fn status(exes: &[String]) -> Result<()> {
    let drs = Drs::open()?;
    for exe in exes {
        match drs.profile_of(exe)? {
            Some((handle, name)) => {
                println!(
                    "{exe}: profile \"{name}\", shader heap {}",
                    describe(drs.heap(handle)?)
                );
            }
            None => println!("{exe}: in no profile, shader heap not set (the driver's 512 MiB)"),
        }
    }
    Ok(())
}

/// Converts a raw NVDRS `SHADER_HEAP_SETTING` DWORD (bytes) to MiB.
const fn bytes_to_mb(bytes: u32) -> u32 {
    bytes >> 20
}

/// Minimum recommended NVIDIA shader heap size in MiB.
const MIN_RECOMMENDED_MB: u32 = 1024;

/// Structured outcome of `victory nv-profile --check` (matching VODKA exit codes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckOutcome {
    /// NVIDIA shader heap already `>= 1024 MiB`.
    Ok,
    /// NVIDIA GPU present, shader heap unset or `< 1024 MiB` (needs Admin UAC).
    NeedsSetup,
    /// Non-NVIDIA GPU or `nvapi64.dll` absent (nothing to do).
    NotNvidia,
    /// Unexpected NVAPI / DRS error.
    Error,
}

impl CheckOutcome {
    const fn exit_code(self) -> i32 {
        match self {
            Self::Ok => 0,
            Self::Error => 1,
            Self::NeedsSetup => 2,
            Self::NotNvidia => 3,
        }
    }
}

/// Classifies per-executable shader heap readings (in raw bytes) into a
/// [`CheckOutcome`]: every executable must have a heap `>= 1024 MiB`.
fn classify_heaps(heaps_bytes: &[Option<u32>]) -> CheckOutcome {
    if !heaps_bytes.is_empty()
        && heaps_bytes
            .iter()
            .all(|v| v.is_some_and(|bytes| bytes_to_mb(bytes) >= MIN_RECOMMENDED_MB))
    {
        CheckOutcome::Ok
    } else {
        CheckOutcome::NeedsSetup
    }
}

/// `victory nv-profile --check`: read-only check without Administrator rights.
///
/// Structured exit codes:
/// - `0`: NVIDIA shader heap already `>= 1024 MiB`
/// - `2`: NVIDIA GPU present, shader heap unset or `< 1024 MiB` (needs Admin UAC)
/// - `3`: non-NVIDIA GPU / `nvapi64.dll` absent (nothing to do)
/// - `1`: error
pub fn check(exes: &[String]) -> i32 {
    let drs = match Drs::open_checked() {
        Ok(drs) => drs,
        Err(OpenError::NotNvidia(why)) => {
            println!("NVIDIA driver profile: nothing to set here ({why})");
            return CheckOutcome::NotNvidia.exit_code();
        }
        Err(OpenError::Failed(err)) => {
            eprintln!("NVIDIA driver profile check failed: {err:#}");
            return CheckOutcome::Error.exit_code();
        }
    };
    let mut heaps = Vec::with_capacity(exes.len());
    for exe in exes {
        match drs.profile_of(exe) {
            Ok(Some((handle, name))) => match drs.heap(handle) {
                Ok(bytes) => {
                    println!(
                        "{exe}: profile \"{name}\", shader heap {}",
                        describe(bytes)
                    );
                    heaps.push(bytes);
                }
                Err(err) => {
                    eprintln!("NVIDIA driver profile check failed for {exe}: {err:#}");
                    return CheckOutcome::Error.exit_code();
                }
            },
            Ok(None) => {
                println!("{exe}: in no profile, shader heap not set (the driver's 512 MiB)");
                heaps.push(None);
            }
            Err(err) => {
                eprintln!("NVIDIA driver profile check failed for {exe}: {err:#}");
                return CheckOutcome::Error.exit_code();
            }
        }
    }
    classify_heaps(&heaps).exit_code()
}

/// The current NVIDIA shader heap for our own executable in MiB, read without admin:
/// `None` = could not read the driver settings, `Some(None)` = in no profile
/// (the driver's default 512 MiB), `Some(Some(mb))` = the profiled value in MiB.
/// For the startup advisor's Device-Lost warning.
pub fn current_heap_mb() -> Option<Option<u32>> {
    let drs = Drs::open().ok()?;
    match drs.profile_of(&own_name()).ok()? {
        Some((handle, _)) => drs.heap(handle).ok().map(|v| v.map(bytes_to_mb)),
        None => Some(None),
    }
}

/// Create or update our profile with the given heap size and put every executable in it.
/// Writes the driver's settings: needs an administrator prompt.
pub fn install(mb: u32, exes: &[String]) -> Result<()> {
    let bytes = checked_bytes(mb)?;
    let drs = Drs::open()?;
    let ours = match drs.find_profile(PROFILE)? {
        Some(handle) => handle,
        None => drs.create_profile(PROFILE)?,
    };
    drs.set_heap(ours, bytes)?;
    for exe in exes {
        match drs.profile_of(exe)? {
            Some((_, name)) if name == PROFILE => println!("{exe}: already in \"{PROFILE}\""),
            Some((handle, name)) => {
                drs.set_heap(handle, bytes)?;
                println!(
                    "{exe}: is in the profile \"{name}\"; the shader heap is set there (remove will not undo that one)"
                );
            }
            None => {
                drs.add_app(ours, exe)?;
                println!("{exe}: added to \"{PROFILE}\"");
            }
        }
    }
    drs.save()?;
    println!(
        "shader heap set to {mb} MiB. Start the game again for it to apply; `victory nv-profile --remove` takes it away."
    );
    Ok(())
}

/// Delete our profile so the driver's own settings apply again. Needs an administrator prompt.
pub fn remove() -> Result<()> {
    let drs = Drs::open()?;
    match drs.find_profile(PROFILE)? {
        Some(handle) => {
            drs.delete_profile(handle)?;
            drs.save()?;
            println!("removed the profile \"{PROFILE}\"; the driver's own settings apply again");
        }
        None => println!("there is no profile \"{PROFILE}\": nothing to remove"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_write_asks_for_an_administrator_prompt() {
        let refused = write_failed("NvAPI_DRS_SetSetting", INVALID_USER_PRIVILEGE).to_string();
        assert!(refused.contains("administrator prompt"), "{refused}");
        assert!(refused.starts_with("NvAPI_DRS_SetSetting"), "{refused}");
        assert!(refused.contains("(-137)"), "{refused}");
    }

    #[test]
    fn other_status_codes_keep_their_number() {
        for (status, text) in [
            (SETTING_NOT_FOUND, "-160"),
            (PROFILE_NOT_FOUND, "-163"),
            (EXECUTABLE_NOT_FOUND, "-166"),
        ] {
            let err = write_failed("NvAPI_DRS_SaveSettings", status).to_string();
            assert_eq!(err, format!("NvAPI_DRS_SaveSettings failed ({text})"));
        }
    }

    #[test]
    fn only_the_offered_sizes_are_accepted() {
        assert_eq!(checked_bytes(1024).unwrap(), 1024 << 20);
        assert_eq!(checked_bytes(2048).unwrap(), 2048 << 20);
        for mb in [0, 512, 1023, 2049, 4096, u32::MAX] {
            let err = checked_bytes(mb).unwrap_err().to_string();
            assert_eq!(err, format!("--mb {mb}: use 1024 or 2048"));
        }
    }

    #[test]
    fn exe_names_are_normalised_and_deduplicated() {
        let extra = [
            "C:\\Games\\Other.EXE".to_owned(),
            "other.exe".to_owned(),
            "bare".to_owned(),
            "  ".to_owned(),
        ];
        let names = exe_names(Some("victory.exe"), &extra);
        assert_eq!(names, ["victory.exe", "Other.EXE", "bare.exe"]);
        assert_eq!(exe_names(None, &[]), ["victory.exe"]);
        // The running executable's own case does not add a second entry.
        assert_eq!(exe_names(Some("C:\\x\\VICTORY.EXE"), &[]), ["victory.exe"]);
    }

    #[test]
    fn describe_names_the_driver_default_when_unset() {
        assert_eq!(describe(Some(1024 << 20)), "1024 MiB (0x40000000)");
        assert_eq!(describe(Some(2048 << 20)), "2048 MiB (0x80000000)");
        assert!(describe(None).contains("512 MiB"));
    }

    #[test]
    fn unicode_round_trips_and_truncates_at_the_buffer() {
        let s = "VIctory (shader heap)";
        assert_eq!(from_unicode(&unicode(s)), s);
        let long = "x".repeat(UNICODE_LEN + 10);
        assert_eq!(from_unicode(&unicode(&long)).len(), UNICODE_LEN - 1);
    }

    #[test]
    fn structure_versions_match_the_driver_layout() {
        assert_eq!(version::<Profile>(1), 4116 | (1 << 16));
        assert_eq!(version::<Application>(1), 12296 | (1 << 16));
        assert_eq!(version::<Setting>(1), 12320 | (1 << 16));
    }

    #[test]
    fn bytes_to_mb_converts_raw_nvdrs_bytes_to_mib() {
        assert_eq!(bytes_to_mb(0), 0);
        assert_eq!(bytes_to_mb(512 << 20), 512);
        assert_eq!(bytes_to_mb(1024 << 20), 1024);
        assert_eq!(bytes_to_mb(2048 << 20), 2048);
    }

    #[test]
    fn check_outcomes_map_to_expected_exit_codes() {
        assert_eq!(CheckOutcome::Ok.exit_code(), 0);
        assert_eq!(CheckOutcome::Error.exit_code(), 1);
        assert_eq!(CheckOutcome::NeedsSetup.exit_code(), 2);
        assert_eq!(CheckOutcome::NotNvidia.exit_code(), 3);

        assert_eq!(classify_heaps(&[Some(1024 << 20)]), CheckOutcome::Ok);
        assert_eq!(
            classify_heaps(&[Some(1024 << 20), Some(2048 << 20)]),
            CheckOutcome::Ok
        );
        assert_eq!(classify_heaps(&[Some(512 << 20)]), CheckOutcome::NeedsSetup);
        assert_eq!(classify_heaps(&[None]), CheckOutcome::NeedsSetup);
        assert_eq!(
            classify_heaps(&[Some(2048 << 20), Some(512 << 20)]),
            CheckOutcome::NeedsSetup
        );
        assert_eq!(classify_heaps(&[]), CheckOutcome::NeedsSetup);
    }
}

/// The `victory nv-profile` command line: show / `--check` / `--mb` / `--remove` and their conflicts.
#[cfg(all(test, windows))]
mod cli_tests {
    use clap::Parser;

    use crate::{Cli, Command};

    fn parse(args: &[&str]) -> Result<(Option<u32>, bool, bool, Vec<String>), clap::Error> {
        let mut full = vec!["victory", "nv-profile"];
        full.extend_from_slice(args);
        match Cli::try_parse_from(full)?.command {
            Command::NvProfile {
                mb,
                remove,
                check,
                exes,
            } => Ok((mb, remove, check, exes)),
            _ => panic!("expected the nv-profile subcommand"),
        }
    }

    #[test]
    fn show_needs_no_arguments() {
        assert_eq!(parse(&[]).unwrap(), (None, false, false, Vec::new()));
    }

    #[test]
    fn check_parses_alone_and_with_extra_exes() {
        assert_eq!(
            parse(&["--check"]).unwrap(),
            (None, false, true, Vec::new())
        );
        assert_eq!(
            parse(&["--check", "--exe", "custom.exe"]).unwrap(),
            (None, false, true, vec!["custom.exe".to_owned()])
        );
    }

    #[test]
    fn check_rejects_mb_and_remove() {
        for args in [&["--check", "--mb", "1024"][..], &["--check", "--remove"][..]] {
            let err = parse(args).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn the_offered_sizes_parse() {
        assert_eq!(parse(&["--mb", "1024"]).unwrap().0, Some(1024));
        assert_eq!(parse(&["--mb", "2048"]).unwrap().0, Some(2048));
    }

    #[test]
    fn remove_parses_alone() {
        assert_eq!(
            parse(&["--remove"]).unwrap(),
            (None, true, false, Vec::new())
        );
    }

    #[test]
    fn remove_rejects_install_and_executable_arguments() {
        for args in [["--mb", "1024"], ["--exe", "other.exe"]] {
            let err = parse(&["--remove", args[0], args[1]]).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn invalid_values_are_rejected() {
        assert!(parse(&["--mb", "junk"]).is_err());
        assert!(parse(&["--mb"]).is_err());
        assert!(parse(&["--mb", "-1"]).is_err());
    }

    #[test]
    fn extra_executables_are_collected() {
        let (mb, remove, check, exes) =
            parse(&["--mb", "1024", "--exe", "a.exe", "--exe", "b.exe"]).unwrap();
        assert_eq!(mb, Some(1024));
        assert!(!remove);
        assert!(!check);
        assert_eq!(exes, ["a.exe", "b.exe"]);
    }

    #[test]
    fn an_unoffered_size_parses_but_is_refused_before_any_driver_call() {
        assert_eq!(parse(&["--mb", "512"]).unwrap().0, Some(512));
        assert!(super::checked_bytes(512).is_err());
    }
}
