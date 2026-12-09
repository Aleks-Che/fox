//! NVIDIA's Aftermath on Windows (`VICTORY_AFTERMATH=<folder>`): the card
//! driver's own record of a fault, taken by the program itself.
//!
//! For a device that asked, the driver keeps what the card was at when it
//! stopped: the kind of fault, the faulting address and the resource it
//! lay in (alive or destroyed, by the name the host gave it), and the
//! shaders that ran. NVIDIA's library (`GFSDK_Aftermath_Lib.x64.dll` of the
//! Aftermath SDK, whose headers are the source of every declaration here:
//! API version 2.27) asks for that and is handed the record as a dump.
//! Without the library the record goes only to Nsight Graphics' crash-dump
//! monitor, which must be installed and running, with the driver's setting
//! changed for the whole machine.
//!
//! The folder then holds, for a fault:
//! - `victory-<pid>-<date>_<time>.nv-gpudmp`: the dump, as Nsight Graphics
//!   opens it;
//! - the same name with `.json`: the dump decoded by the library, without
//!   the shaders' lines (that needs each shader's code by the driver's hash
//!   of it, which is not kept);
//! - `shader-<id>.nvdbg`: the driver's line tables of the shaders in the
//!   dump, which Nsight Graphics reads beside it.
//!
//! Built only with the `aftermath` feature. The library is looked for in
//! `VICTORY_AFTERMATH_PATH`, else beside the program; it is shipped
//! separately, never committed. Nothing is loaded without the switch. Not
//! under Wine, where D3D12 is vkd3d-proton and not NVIDIA's driver: the
//! library loads there and refuses to enable crash dumps.
//!
//! The driver's features asked for: resource tracking and the shaders'
//! debug information. Not its shader error reporting, with which the card
//! stops at reads it otherwise lets pass; not event markers, which the
//! host does not set; not call stacks. Resources are named for the dump
//! when device-removed data is on (`VICTORY_D3D12_DRED`, a diagnostics
//! build) or a frame is being recorded (`VICTORY_RECORD`): the host's
//! naming (`crate::host::name`) follows those switches.

use std::ffi::{c_char, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::ID3D12Device;
use windows::core::Interface;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW};

/// `GFSDK_Aftermath_Version_API`: the library refuses another.
const API: u32 = 0x21B;
const DLL: &str = "GFSDK_Aftermath_Lib.x64.dll";

/// `GFSDK_Aftermath_GpuCrashDumpWatchedApiFlags_DX`.
const WATCH_DX: u32 = 0x1;
/// `GFSDK_Aftermath_GpuCrashDumpFeatureFlags_DeferDebugInfoCallbacks`: the
/// library keeps the shaders' debug information and hands over, at a dump,
/// only that of the shaders in it (else one call for every shader the
/// driver compiles).
const DEFER_DEBUG_INFO: u32 = 0x1;
/// `GFSDK_Aftermath_FeatureFlags_EnableResourceTracking` and
/// `_GenerateShaderDebugInfo`.
const FEATURES: u32 = 0x2 | 0x8;
/// `GFSDK_Aftermath_GpuCrashDumpDecoderFlags_ALL_INFO` without
/// `_SHADER_MAPPING_INFO`.
const DECODE: u32 = 0x3FFF & !0x100;
/// `GFSDK_Aftermath_GpuCrashDumpDescriptionKey_ApplicationName`.
const KEY_APPLICATION: u32 = 0x1;

/// `GFSDK_Aftermath_CrashDump_Status`.
const NOT_STARTED: u32 = 0;
const COLLECTING_FAILED: u32 = 2;
const FINISHED: u32 = 4;
const UNKNOWN: u32 = 5;

/// How long after a dump the run is ended if nothing else ended it.
const END_S: u64 = 15;

/// `GFSDK_Aftermath_GpuCrashDumpCb` and `_ShaderDebugInfoCb`: the data, its
/// size, the user pointer.
type DataCb = unsafe extern "C" fn(*const c_void, u32, *mut c_void);
/// `PFN_GFSDK_Aftermath_AddGpuCrashDumpDescription`.
type AddDescription = unsafe extern "C" fn(u32, *const c_char);
/// `GFSDK_Aftermath_GpuCrashDumpDescriptionCb`.
type DescriptionCb = unsafe extern "C" fn(AddDescription, *mut c_void);

/// `GFSDK_Aftermath_EnableGpuCrashDumps(version, watched APIs, flags, dump
/// callback, debug information callback, description callback, marker
/// callback, user pointer)`.
type EnableFn = unsafe extern "C" fn(
    u32,
    u32,
    u32,
    Option<DataCb>,
    Option<DataCb>,
    Option<DescriptionCb>,
    *const c_void,
    *mut c_void,
) -> u32;
/// `GFSDK_Aftermath_DX12_Initialize(version, flags, device)`.
type InitializeFn = unsafe extern "C" fn(u32, u32, *mut c_void) -> u32;
/// `GFSDK_Aftermath_GetCrashDumpStatus(out status)`.
type StatusFn = unsafe extern "C" fn(*mut u32) -> u32;
/// `GFSDK_Aftermath_GetShaderDebugInfoIdentifier(version, data, size, out id)`.
type IdentifierFn = unsafe extern "C" fn(u32, *const c_void, u32, *mut [u64; 2]) -> u32;
/// `GFSDK_Aftermath_GpuCrashDump_CreateDecoder(version, dump, size, out decoder)`.
type CreateDecoderFn = unsafe extern "C" fn(u32, *const c_void, u32, *mut *mut c_void) -> u32;
/// `GFSDK_Aftermath_GpuCrashDump_DestroyDecoder(decoder)`.
type DestroyDecoderFn = unsafe extern "C" fn(*mut c_void) -> u32;
/// `GFSDK_Aftermath_GpuCrashDump_GenerateJSON(decoder, decoder flags, format
/// flags, three lookup callbacks, user pointer, out size)`.
type GenerateJsonFn = unsafe extern "C" fn(
    *mut c_void,
    u32,
    u32,
    *const c_void,
    *const c_void,
    *const c_void,
    *mut c_void,
    *mut u32,
) -> u32;
/// `GFSDK_Aftermath_GpuCrashDump_GetJSON(decoder, buffer size, buffer)`.
type GetJsonFn = unsafe extern "C" fn(*mut c_void, u32, *mut c_char) -> u32;

/// The library with crash dumps enabled, and the dumps' folder. The module
/// handle is intentionally kept loaded for the lifetime of the process.
struct Lib {
    folder: PathBuf,
    initialize: InitializeFn,
    status: StatusFn,
    identifier: IdentifierFn,
    create_decoder: CreateDecoderFn,
    destroy_decoder: DestroyDecoderFn,
    generate_json: GenerateJsonFn,
    get_json: GetJsonFn,
}

static LIB: OnceLock<Lib> = OnceLock::new();

/// The dumps' folder the switch asks for: `VICTORY_AFTERMATH=<folder>`,
/// nothing when unset or empty; never under Wine (vkd3d-proton, not
/// NVIDIA's driver).
fn asked_folder(value: Option<&std::ffi::OsStr>, wine: bool) -> Option<PathBuf> {
    let folder = value.filter(|v| !v.is_empty())?;
    if wine {
        return None;
    }
    Some(PathBuf::from(folder))
}

/// Whether we run under Wine (its ntdll exports `wine_get_version`).
fn on_wine() -> bool {
    static WINE: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
        // SAFETY: plain lookups in ntdll, always loaded.
        unsafe {
            let ntdll = GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
            !ntdll.is_null() && GetProcAddress(ntdll, c"wine_get_version".as_ptr().cast()).is_some()
        }
    });
    *WINE
}

/// The dumps' folder, if the switch is set and this is Windows itself.
fn folder() -> Option<&'static PathBuf> {
    static FOLDER: OnceLock<Option<PathBuf>> = OnceLock::new();
    FOLDER
        .get_or_init(|| {
            let value = std::env::var_os("VICTORY_AFTERMATH");
            let wine = on_wine();
            if value.as_deref().is_some_and(|v| !v.is_empty()) && wine {
                tracing::warn!("Aftermath (VICTORY_AFTERMATH): not under Wine; off");
            }
            asked_folder(value.as_deref(), wine)
        })
        .as_ref()
}

/// Where the library is looked for: `VICTORY_AFTERMATH_PATH`'s folder, else
/// beside the program (the bare name, which the loader resolves from the
/// program's folder first).
fn library_path(dir: Option<&std::ffi::OsStr>) -> PathBuf {
    match dir.filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir).join(DLL),
        None => PathBuf::from(DLL),
    }
}

/// `GFSDK_Aftermath_SUCCEED`.
fn ok(result: u32) -> bool {
    result & 0xFFF0_0000 != 0xBAD0_0000
}

/// A `GFSDK_Aftermath_Result` for the log: the failures of enabling and
/// of the device's initialisation by name.
fn said(result: u32) -> String {
    let name = match result {
        0xBAD0_0001 => "the library is of another API version",
        0xBAD0_0003 => "not an NVIDIA card",
        0xBAD0_0007 => "the driver's NvAPI is too old",
        0xBAD0_0009 => "already initialised",
        0xBAD0_000B => "the driver failed to initialise it",
        0xBAD0_000C => "the driver is too old",
        0xBAD0_0014 => "this D3D12 runtime is not supported",
        0xBAD0_0015 => "a tool that intercepts D3D12 is in the process (PIX)",
        0xBAD0_0016 => {
            "forced off for this user (registry, NVIDIA Corporation\\Nsight Aftermath\\ForceOff)"
        }
        _ => "",
    };
    if name.is_empty() {
        format!("result {result:#x}")
    } else {
        format!("{name} (result {result:#x})")
    }
}

/// Loads the library and enables crash dumps, if the switch is set; says
/// why not. Before the host device is made: the library takes no device
/// made earlier.
pub(crate) fn enable() {
    let Some(folder) = folder() else { return };
    let path = library_path(std::env::var_os("VICTORY_AFTERMATH_PATH").as_deref());
    enable_in(folder, &path);
}

/// [`enable`] for a named folder and library path.
fn enable_in(folder: &Path, path: &Path) {
    if let Err(error) = std::fs::create_dir_all(folder) {
        tracing::warn!(folder = %folder.display(), %error, "Aftermath: the dumps' folder cannot be made; off");
        return;
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: a NUL-terminated path; flags 0 give `LoadLibraryW`'s search
    // order, which finds the library beside the program.
    let module = unsafe { LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), 0) };
    if module.is_null() {
        let error = std::io::Error::last_os_error();
        tracing::warn!(
            path = %path.display(),
            %error,
            "Aftermath: the library did not load (VICTORY_AFTERMATH_PATH names its folder, else it lies beside the program); off"
        );
        return;
    }
    // An export of the library as the function its header declares.
    macro_rules! export {
        ($name:literal, $t:ty) => {{
            // SAFETY: a NUL-terminated name, a module that stays loaded.
            match unsafe { GetProcAddress(module, concat!($name, "\0").as_ptr()) } {
                // SAFETY: the export has the signature the SDK header gives
                // it, which the type named here declares.
                Some(export) => unsafe {
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, $t>(export)
                },
                None => {
                    tracing::warn!(path = %path.display(), "Aftermath: the library has no {}; off", $name);
                    return;
                }
            }
        }};
    }
    let enable: EnableFn = export!("GFSDK_Aftermath_EnableGpuCrashDumps", EnableFn);
    let lib = Lib {
        folder: folder.to_owned(),
        initialize: export!("GFSDK_Aftermath_DX12_Initialize", InitializeFn),
        status: export!("GFSDK_Aftermath_GetCrashDumpStatus", StatusFn),
        identifier: export!("GFSDK_Aftermath_GetShaderDebugInfoIdentifier", IdentifierFn),
        create_decoder: export!(
            "GFSDK_Aftermath_GpuCrashDump_CreateDecoder",
            CreateDecoderFn
        ),
        destroy_decoder: export!(
            "GFSDK_Aftermath_GpuCrashDump_DestroyDecoder",
            DestroyDecoderFn
        ),
        generate_json: export!("GFSDK_Aftermath_GpuCrashDump_GenerateJSON", GenerateJsonFn),
        get_json: export!("GFSDK_Aftermath_GpuCrashDump_GetJSON", GetJsonFn),
    };
    // SAFETY: the call as the header declares it; the callbacks are
    // functions of ours that live as long as the process. None comes
    // before a device has faulted, by when `LIB` is set.
    let result = unsafe {
        enable(
            API,
            WATCH_DX,
            DEFER_DEBUG_INFO,
            Some(on_dump),
            Some(on_debug_info),
            Some(on_description),
            std::ptr::null(),
            std::ptr::null_mut(),
        )
    };
    if !ok(result) {
        tracing::warn!(
            "Aftermath: crash dumps were not enabled: {}; off",
            said(result)
        );
        return;
    }
    let _ = LIB.set(lib);
}

/// Asks the driver for its features on the host device, just made (the
/// driver tracks the resources made after this).
pub(crate) fn initialize(device: &ID3D12Device) {
    let Some(lib) = LIB.get() else { return };
    // SAFETY: the call as the header declares it, on a live device.
    let result = unsafe { (lib.initialize)(API, FEATURES, device.as_raw()) };
    if ok(result) {
        tracing::debug!(
            folder = %lib.folder.display(),
            "Aftermath: on; the driver tracks resources and keeps the shaders' debug information, and a fault's dump goes to the folder"
        );
    } else {
        tracing::warn!(
            "Aftermath: the device did not take it: {}; a dump, if one comes, has the fault alone",
            said(result)
        );
    }
}

/// How long to wait for the dump in state `status`: 10 s for the driver to
/// say it saw a fault of the card (a device removed for another reason has
/// none), then 30 s for the dump itself.
fn wait_limit(status: u32) -> u64 {
    if status == NOT_STARTED || status == UNKNOWN {
        10
    } else {
        30
    }
}

/// After the host device was found removed: waits until the driver has
/// handed its dump over and [`on_dump`] has written it, so that the
/// process does not end under it.
pub(crate) fn wait_dump() {
    let Some(lib) = LIB.get() else { return };
    let began = Instant::now();
    let mut status = UNKNOWN;
    loop {
        // SAFETY: the call as the header declares it.
        let result = unsafe { (lib.status)(&mut status) };
        if !ok(result) {
            tracing::error!("Aftermath: the dump's state was not said: {}", said(result));
            return;
        }
        if status == FINISHED
            || status == COLLECTING_FAILED
            || began.elapsed() > Duration::from_secs(wait_limit(status))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    match status {
        // Said by `on_dump`.
        FINISHED => {}
        COLLECTING_FAILED => tracing::error!("Aftermath: the driver could not collect its dump"),
        NOT_STARTED | UNKNOWN => {
            tracing::error!("Aftermath: no dump, the driver named no fault of the card in 10 s")
        }
        _ => tracing::error!("Aftermath: the dump was not whole after 30 s (state {status})"),
    }
}

/// The local time as `<date>_<time>`, as the crash-dump monitor names its
/// dumps.
fn stamp() -> String {
    let mut t = windows_sys::Win32::Foundation::SYSTEMTIME::default();
    // SAFETY: a plain query into a structure of ours.
    unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t) };
    format!(
        "{:04}{:02}{:02}_{:02}{:02}{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

impl Lib {
    /// The dump decoded as JSON text.
    ///
    /// # Safety
    /// `dump` is a dump of `size` bytes, as the library handed it over.
    unsafe fn json(&self, dump: *const c_void, size: u32) -> Result<Vec<u8>, String> {
        let mut decoder = std::ptr::null_mut();
        // SAFETY: the calls as the header declares them; the lookup
        // callbacks are optional and serve the mapping left out of `DECODE`.
        unsafe {
            let result = (self.create_decoder)(API, dump, size, &mut decoder);
            if !ok(result) {
                return Err(said(result));
            }
            let mut length = 0u32;
            let mut result = (self.generate_json)(
                decoder,
                DECODE,
                0,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                &mut length,
            );
            let mut text = vec![0u8; length as usize];
            if ok(result) && length > 0 {
                result = (self.get_json)(decoder, length, text.as_mut_ptr().cast());
            }
            (self.destroy_decoder)(decoder);
            if !ok(result) {
                return Err(said(result));
            }
            // The text ends in a zero.
            while text.last() == Some(&0) {
                text.pop();
            }
            Ok(text)
        }
    }
}

/// The driver's dump of a fault, on a thread of the driver's: written to
/// the folder, and decoded beside it. The card has stopped, and a thread
/// of ours that waits on it may wait for good: the run is ended from here
/// [`END_S`] seconds on, if the thread that finds the device removed has
/// not ended it by then (`crate::host::fail`, which waits for this call
/// to return).
unsafe extern "C" fn on_dump(dump: *const c_void, size: u32, _user: *mut c_void) {
    let Some(lib) = LIB.get() else { return };
    if dump.is_null() {
        return;
    }
    // SAFETY: the library's data, valid for this call.
    let bytes = unsafe { std::slice::from_raw_parts(dump.cast::<u8>(), size as usize) };
    let path = lib.folder.join(format!(
        "victory-{}-{}.nv-gpudmp",
        std::process::id(),
        stamp()
    ));
    match std::fs::write(&path, bytes) {
        Ok(()) => {
            tracing::error!(path = %path.display(), bytes = size, "Aftermath: the card driver's dump of a fault")
        }
        Err(error) => {
            tracing::error!(path = %path.display(), %error, "Aftermath: the dump could not be written")
        }
    }
    // SAFETY: the dump as handed over.
    match unsafe { lib.json(dump, size) } {
        Ok(text) => {
            let path = path.with_extension("json");
            match std::fs::write(&path, text) {
                Ok(()) => tracing::error!(path = %path.display(), "Aftermath: the dump decoded"),
                Err(error) => {
                    tracing::error!(path = %path.display(), %error, "Aftermath: the decoded dump could not be written")
                }
            }
        }
        Err(why) => tracing::error!("Aftermath: the dump was not decoded: {why}"),
    }
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(END_S));
        crate::host::fail(format_args!(
            "the card driver wrote a fault's dump (Aftermath) {END_S} s ago and the run did not end"
        ));
    });
}

/// The driver's line tables of one shader in a dump (before [`on_dump`]):
/// written to the folder under the name NVIDIA's sample gives them, the
/// identifier the dump refers to them by.
unsafe extern "C" fn on_debug_info(data: *const c_void, size: u32, _user: *mut c_void) {
    let Some(lib) = LIB.get() else { return };
    if data.is_null() {
        return;
    }
    let mut id = [0u64; 2];
    // SAFETY: the call as the header declares it, on the library's data.
    let result = unsafe { (lib.identifier)(API, data, size, &mut id) };
    if !ok(result) {
        tracing::error!(
            "Aftermath: a shader's debug information has no identifier: {}",
            said(result)
        );
        return;
    }
    // SAFETY: the library's data, valid for this call.
    let bytes = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), size as usize) };
    let path = lib
        .folder
        .join(format!("shader-{:016x}-{:016x}.nvdbg", id[0], id[1]));
    if let Err(error) = std::fs::write(&path, bytes) {
        tracing::error!(path = %path.display(), %error, "Aftermath: a shader's debug information could not be written");
    }
}

/// What the dump says of the program that made it.
unsafe extern "C" fn on_description(add: AddDescription, _user: *mut c_void) {
    // SAFETY: the library's function, called on this thread before the
    // callback returns, as it asks.
    unsafe { add(KEY_APPLICATION, c"victory".as_ptr()) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn the_switch_names_the_dumps_folder() {
        assert_eq!(asked_folder(None, false), None);
        assert_eq!(asked_folder(Some(OsStr::new("")), false), None);
        assert_eq!(
            asked_folder(Some(OsStr::new("dumps")), false),
            Some(PathBuf::from("dumps"))
        );
        // Under Wine the library loads and refuses: nothing is asked for.
        assert_eq!(asked_folder(Some(OsStr::new("dumps")), true), None);
    }

    #[test]
    fn the_library_is_looked_for_where_the_path_says() {
        assert_eq!(library_path(None), PathBuf::from(DLL));
        assert_eq!(library_path(Some(OsStr::new(""))), PathBuf::from(DLL));
        assert_eq!(
            library_path(Some(OsStr::new("sdk"))),
            PathBuf::from("sdk").join(DLL)
        );
    }

    #[test]
    fn results_map_to_their_names() {
        assert!(ok(0));
        assert!(ok(0x1));
        assert!(!ok(0xBAD0_0001));
        assert!(!ok(0xBAD0_0016));
        assert!(said(0xBAD0_0001).contains("another API version"));
        assert!(said(0xBAD0_0003).contains("not an NVIDIA card"));
        assert!(said(0xBAD0_0007).contains("NvAPI is too old"));
        assert!(said(0xBAD0_0009).contains("already initialised"));
        assert!(said(0xBAD0_000B).contains("failed to initialise"));
        assert!(said(0xBAD0_000C).contains("driver is too old"));
        assert!(said(0xBAD0_0014).contains("runtime is not supported"));
        assert!(said(0xBAD0_0015).contains("PIX"));
        assert!(said(0xBAD0_0016).contains("ForceOff"));
        // An unnamed result keeps its number.
        assert!(said(0x1234).contains("0x1234"));
    }

    #[test]
    fn the_dump_wait_gives_the_driver_10_s_and_the_dump_30() {
        assert_eq!(wait_limit(NOT_STARTED), 10);
        assert_eq!(wait_limit(UNKNOWN), 10);
        assert_eq!(wait_limit(1), 30); // collecting
        assert_eq!(wait_limit(FINISHED), 30);
        assert_eq!(wait_limit(COLLECTING_FAILED), 30);
    }

    #[test]
    fn without_the_library_nothing_is_enabled() {
        let dir = tempfile::tempdir().unwrap();
        enable_in(dir.path(), &dir.path().join("missing").join(DLL));
        assert!(LIB.get().is_none());
        // The folder was made; no dump is in it.
        assert!(dir.path().is_dir());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// A fault of the card leaves a dump in the folder. Requires an NVIDIA
    /// card, the Aftermath library and `VICTORY_AFTERMATH=<folder>`; the
    /// fault is a compute shader that never ends, which the driver's TDR
    /// turns into a device removal. Ignored by default: it resets the
    /// card's driver. On the rig, with the switch set and the library
    /// beside the test binary (or `VICTORY_AFTERMATH_PATH` naming it):
    /// `cargo test -p victory-gpu --lib --features aftermath -- --ignored aftermath`
    #[test]
    #[ignore]
    fn a_fault_of_the_card_leaves_a_dump() {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
        use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::core::s;

        let Some(folder) = folder() else {
            return; // the switch is off
        };
        enable();
        if LIB.get().is_none() {
            return; // no library beside the program: nothing to test
        }
        // A device of the test's own: the shared host device must survive.
        let mut device: Option<ID3D12Device> = None;
        // SAFETY: plain D3D12 object creation with valid descriptions.
        unsafe {
            if D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device).is_err() {
                return; // no host GPU here
            }
        }
        let device = device.unwrap();
        if crate::indirect::vendor_id(&device) != Some(0x10DE) {
            return; // Aftermath is NVIDIA's
        }
        initialize(&device);
        // SAFETY: as above; nothing is read before the work has run.
        unsafe {
            let source = r#"
RWByteAddressBuffer buf : register(u0);
[RootSignature("UAV(u0)")]
[numthreads(1, 1, 1)]
void main() {
    [loop] while (true) { buf.Store(0u, buf.Load(0u) + 1u); }
}
"#;
            let mut code: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
            D3DCompile(
                source.as_ptr().cast(),
                source.len(),
                s!("aftermath-fault"),
                None,
                None,
                s!("main"),
                s!("cs_5_1"),
                0,
                0,
                &mut code,
                None,
            )
            .unwrap();
            let code = code.unwrap();
            let bytes = std::slice::from_raw_parts(
                code.GetBufferPointer().cast::<u8>(),
                code.GetBufferSize(),
            );
            let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes).unwrap();
            let pso: ID3D12PipelineState = device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: bytes.as_ptr().cast(),
                        BytecodeLength: bytes.len(),
                    },
                    ..Default::default()
                })
                .unwrap();
            let mut buffer: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_DEFAULT,
                        ..Default::default()
                    },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: 4096,
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        ..Default::default()
                    },
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                )
                .unwrap();
            let buffer = buffer.unwrap();
            let heap: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 1,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    ..Default::default()
                })
                .unwrap();
            let at = heap.GetCPUDescriptorHandleForHeapStart();
            let uav_desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_UAV {
                        FirstElement: 0,
                        NumElements: 1024,
                        StructureByteStride: 0,
                        CounterOffsetInBytes: 0,
                        Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                    },
                },
            };
            device.CreateUnorderedAccessView(&buffer, None::<&ID3D12Resource>, Some(&uav_desc), at);
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .unwrap();
            let allocator: ID3D12CommandAllocator = device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .unwrap();
            let list: ID3D12GraphicsCommandList = device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                .unwrap();
            list.SetComputeRootSignature(&root);
            list.SetPipelineState(&pso);
            list.SetDescriptorHeaps(&[Some(heap.clone())]);
            list.SetComputeRootDescriptorTable(0, heap.GetGPUDescriptorHandleForHeapStart());
            list.Dispatch(1, 1, 1);
            list.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
            // The shader never ends: the driver's TDR removes the device.
            let deadline = Instant::now() + Duration::from_secs(30);
            while device.GetDeviceRemovedReason().is_ok() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
            }
            assert!(
                device.GetDeviceRemovedReason().is_err(),
                "the card did not fault"
            );
        }
        wait_dump();
        // Only this process's dumps: the folder may hold earlier runs'.
        let prefix = format!("victory-{}-", std::process::id());
        let dumps = std::fs::read_dir(folder)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name().to_string_lossy().starts_with(&prefix)
                    && e.path().extension().is_some_and(|x| x == "nv-gpudmp")
            })
            .count();
        assert!(dumps > 0, "no dump in {}", folder.display());
        // The dump's end-of-run thread would abort the process END_S seconds
        // on; the test is over, and the card's driver was just reset.
        std::process::exit(0);
    }
}
