//! Dynamic DirectX 12 Agility SDK exports: one binary works on both Windows 10
//! (with `D3D12\D3D12Core.dll` beside `victory.exe`) and Windows 11 (with or
//! without the `D3D12\` folder).
//!
//! Windows 10's inbox Direct3D 12 stops at Shader Model 6.5 and refuses root
//! signatures with directly-indexed descriptor heaps. Exporting
//! `D3D12SDKVersion` and `D3D12SDKPath` lets `d3d12.dll` load Microsoft's
//! redistributable `D3D12Core.dll` staged by `cargo xtask agility` (1.620.2).
//!
//! A fixed version above the OS inbox runtime causes `D3D12_ERROR_INVALID_REDIST`
//! on Windows 11 when no `D3D12\` folder is present. Because `build.rs`
//! delay-loads `d3d12.dll`, [`init`] runs at the top of `main()` before
//! `d3d12.dll` loads, probing `D3D12\D3D12Core.dll` first and otherwise
//! matching `System32\D3D12Core.dll` (clamped to [`TESTED`]).
//!
//! `VICTORY_AGILITY=0|off|system` asks for Windows' own runtime instead of
//! the staged one, so a device removal that goes with the Agility SDK's
//! runtime can be told from one that does not. On Windows 10 our Shader
//! Model 6.6 shaders then do not run (the inbox runtime stops at 6.5);
//! [`init`] says so. Unset or any other value keeps the staged runtime.

#![allow(non_upper_case_globals)]

use std::sync::atomic::{AtomicU32, Ordering};

/// Default Agility SDK version staged by `cargo xtask agility` (`1.620.2`).
/// Stored in `.data` as an `AtomicU32` so static PE checks see 620 and [`init`]
/// updates it at startup before delay-loaded `d3d12.dll` reads it.
const STAGED_DEFAULT: u32 = 620;

/// Highest inbox OS runtime version requested when no `D3D12\` folder is
/// present beside `victory.exe`.
const TESTED: u32 = 614;

/// Read by Direct3D 12 when `d3d12.dll` loads; updated by [`init`] first.
#[unsafe(no_mangle)]
#[used]
pub static D3D12SDKVersion: AtomicU32 = AtomicU32::new(STAGED_DEFAULT);

/// Exported `const char*` pointing to the Agility SDK folder relative to `victory.exe`.
#[repr(transparent)]
pub struct SdkPath(*const std::ffi::c_char);

// SAFETY: points to a `'static` NUL-terminated ASCII string literal, never mutated.
unsafe impl Sync for SdkPath {}

/// Where `D3D12Core.dll` lives relative to `victory.exe`.
#[unsafe(no_mangle)]
#[used]
pub static D3D12SDKPath: SdkPath = SdkPath(c".\\D3D12\\".as_ptr());

/// Parses the Agility SDK version of a `D3D12Core.dll` (`1.<sdk>.<patch>.0`,
/// e.g. `1.620.2.0`) from its `VS_FIXEDFILEINFO` block.
fn agility_version(dll: &[u8]) -> Option<u32> {
    let signature = 0xFEEF_04BD_u32.to_le_bytes();
    let at = dll.windows(4).position(|w| w == signature)?;
    let most = u32::from_le_bytes(dll.get(at + 8..at + 12)?.try_into().ok()?);
    let (major, minor) = (most >> 16, most & 0xffff);
    (major == 1 && minor >= 600).then_some(minor)
}

/// Reads the `D3D12SDKVersion` u32 export from a PE32+ `D3D12Core.dll`
/// (used for `System32\D3D12Core.dll` and as a fallback for staged DLLs).
fn exported_sdk_version(dll: &[u8]) -> Option<u32> {
    let u16_at = |at: usize| Some(u16::from_le_bytes(dll.get(at..at + 2)?.try_into().ok()?));
    let u32_at = |at: usize| Some(u32::from_le_bytes(dll.get(at..at + 4)?.try_into().ok()?));
    let pe = u32_at(0x3c)? as usize;
    (dll.get(pe..pe + 4)? == b"PE\0\0").then_some(())?;
    let sections = usize::from(u16_at(pe + 6)?);
    let optional = pe + 24;
    let table = optional + usize::from(u16_at(pe + 20)?);
    // PE32+ only: the export directory is data directory 0 at offset 112.
    (u16_at(optional)? == 0x20b).then_some(())?;
    let offset = |rva: u32| -> Option<usize> {
        (0..sections).find_map(|i| {
            let s = table + i * 40;
            let (size, va, raw_size, raw) = (
                u32_at(s + 8)?,
                u32_at(s + 12)?,
                u32_at(s + 16)?,
                u32_at(s + 20)?,
            );
            (va <= rva && rva < va + size.max(raw_size)).then(|| (rva - va + raw) as usize)
        })
    };
    let exports = offset(u32_at(optional + 112)?)?;
    let count = u32_at(exports + 24)? as usize;
    let functions_at = offset(u32_at(exports + 28)?)?;
    let names_at = offset(u32_at(exports + 32)?)?;
    let ordinals_at = offset(u32_at(exports + 36)?)?;
    (0..count).find_map(|i| {
        let name = offset(u32_at(names_at + 4 * i)?)?;
        if dll.get(name..name + 16)? != b"D3D12SDKVersion\0" {
            return None;
        }
        let ordinal = usize::from(u16_at(ordinals_at + 2 * i)?);
        u32_at(offset(u32_at(functions_at + 4 * ordinal)?)?)
    })
}

/// Windows' inbox runtime version (`System32\D3D12Core.dll`), clamped to
/// [`TESTED`]; `4` if unavailable (Windows 10 before 2004 ignores the export).
fn os_runtime() -> u32 {
    let system = std::env::var_os("SystemRoot")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| r"C:\Windows".into());
    std::fs::read(system.join("System32").join("D3D12Core.dll"))
        .ok()
        .and_then(|dll| exported_sdk_version(&dll))
        .map_or(4, |v| v.min(TESTED))
}

/// `VICTORY_AGILITY=0|off|system` (trimmed, case-sensitive): Windows' own
/// runtime is asked for. Unset or any other value keeps the staged one.
fn agility_off(value: Option<&str>) -> bool {
    value.is_some_and(|v| matches!(v.trim(), "0" | "off" | "system"))
}

/// The staged `D3D12\D3D12Core.dll`'s own SDK version, if it is an Agility
/// SDK runtime at all.
fn staged_version(bytes: &[u8]) -> Option<u32> {
    agility_version(bytes).or_else(|| exported_sdk_version(bytes))
}

/// The SDK version to ask Windows for. A staged file of another version
/// than 620 is asked for as it is: asking 620 of a 1.618 or 1.614 file makes
/// Windows refuse Direct3D 12 altogether (`D3D12_ERROR_INVALID_REDIST`,
/// 0x887E0003). With the off switch, or no staged runtime, Windows' own.
fn chosen_version(off: bool, staged: Option<&[u8]>) -> u32 {
    if off {
        return os_runtime();
    }
    staged.and_then(staged_version).unwrap_or_else(os_runtime)
}

/// What the off switch says: the reason, and what is lost with it.
fn off_message(version: u32, value: &str) -> String {
    format!(
        "D3D12 runtime: asking Windows for SDK version {version} (VICTORY_AGILITY={value}): \
         the staged Agility runtime is left out; on Windows 10 our Shader Model 6.6 \
         shaders then do not run (the inbox runtime stops at 6.5)"
    )
}

/// Sets [`D3D12SDKVersion`] to match `D3D12\D3D12Core.dll` beside `victory.exe`
/// if present, or Windows' inbox `System32\D3D12Core.dll` otherwise.
/// `VICTORY_AGILITY=0|off|system` always takes Windows' own.
///
/// Must be called at the very top of `main()`, before anything triggers the
/// delay-loaded import of `d3d12.dll`.
pub fn init() {
    let asked = std::env::var("VICTORY_AGILITY").ok();
    let off = agility_off(asked.as_deref());
    let core = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("D3D12").join("D3D12Core.dll")));
    let staged = core.as_deref().and_then(|c| std::fs::read(c).ok());
    if !off && staged.as_deref().is_some_and(|b| staged_version(b).is_none()) {
        println!(
            "D3D12\\D3D12Core.dll is not a D3D12 Agility SDK runtime: Windows' own is used."
        );
    }
    let version = chosen_version(off, staged.as_deref());
    if off {
        println!(
            "{}",
            off_message(version, asked.as_deref().map(str::trim).unwrap_or("0"))
        );
    }
    D3D12SDKVersion.store(version, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_runtime_never_asks_above_the_tested_version() {
        assert!(os_runtime() <= TESTED);
    }

    #[test]
    fn a_file_without_version_info_is_not_an_agility_runtime() {
        assert_eq!(agility_version(b"not a dll"), None);
        assert_eq!(exported_sdk_version(b"not a dll"), None);
    }

    #[test]
    fn agility_version_parses_vs_fixedfileinfo() {
        let mut fake = vec![0u8; 32];
        fake[4..8].copy_from_slice(&0xFEEF_04BD_u32.to_le_bytes());
        // major=1, minor=620
        let most: u32 = (1 << 16) | 620;
        fake[12..16].copy_from_slice(&most.to_le_bytes());
        assert_eq!(agility_version(&fake), Some(620));

        // Inbox Windows 10 file version (major=10, minor=0) is rejected.
        let win10: u32 = 10 << 16;
        fake[12..16].copy_from_slice(&win10.to_le_bytes());
        assert_eq!(agility_version(&fake), None);
    }

    /// A fake `D3D12Core.dll` whose `VS_FIXEDFILEINFO` names SDK version `minor`.
    fn fake_runtime(minor: u32) -> Vec<u8> {
        let mut fake = vec![0u8; 32];
        fake[4..8].copy_from_slice(&0xFEEF_04BD_u32.to_le_bytes());
        fake[12..16].copy_from_slice(&((1u32 << 16) | minor).to_le_bytes());
        fake
    }

    #[test]
    fn the_off_switch_parses_0_off_system_only() {
        for value in ["0", "off", "system", " 0 ", " off "] {
            assert!(agility_off(Some(value)), "{value:?}");
        }
        // Unset and anything else (1 included) keeps the staged runtime.
        for value in [None, Some(""), Some("1"), Some("on"), Some("00"), Some("Off")] {
            assert!(!agility_off(value), "{value:?}");
        }
    }

    #[test]
    fn without_a_staged_runtime_windows_own_is_asked_for() {
        assert_eq!(chosen_version(false, None), os_runtime());
    }

    #[test]
    fn the_off_switch_takes_windows_own_even_with_a_staged_runtime() {
        assert_eq!(chosen_version(true, Some(&fake_runtime(620))), os_runtime());
        assert_eq!(chosen_version(true, None), os_runtime());
    }

    #[test]
    fn a_staged_runtime_of_another_version_is_asked_for_as_it_is() {
        // Asking 620 of a 1.618 or 1.614 file makes Windows refuse Direct3D 12
        // altogether (0x887E0003): the file's own version is asked for.
        assert_eq!(chosen_version(false, Some(&fake_runtime(620))), 620);
        assert_eq!(chosen_version(false, Some(&fake_runtime(618))), 618);
        assert_eq!(chosen_version(false, Some(&fake_runtime(614))), 614);
        // A file that is no Agility runtime: Windows' own.
        assert_eq!(chosen_version(false, Some(b"not a dll")), os_runtime());
    }

    #[test]
    fn the_off_log_names_the_reason_and_what_is_lost() {
        let text = off_message(614, "0");
        assert!(text.contains("VICTORY_AGILITY=0"), "{text}");
        assert!(text.contains("614"), "{text}");
        assert!(text.contains("Shader Model 6.6"), "{text}");
    }
}
