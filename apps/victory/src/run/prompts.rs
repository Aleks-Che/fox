//! Button-prompt wiring (`VICTORY_PROMPTS=auto|keys|playstation|xbox`):
//! resolves the prompt style, feeds custom `VICTORY_CONTROLS_FILE` key bindings
//! and the active Windows keyboard layout's printed letters into
//! `victory_game::prompts`, and installs the build-checked UI movie hook.
//!
//! Strictly opt-in: when `VICTORY_PROMPTS` is unset, empty, `0`, `off`, or
//! `xbox`, zero pad probes run and zero hooks are installed.

use std::ffi::OsStr;

use victory_game::pad::PadControl;
#[cfg(windows)]
use victory_game::prompts::{self, PromptsAsked, Style};

/// Controls file names matching `victory_hle::modules::gameinput::FUNCTIONS`
/// in the exact same order, with their default virtual-key pairs.
const CONTROL_DEFAULTS: [(&str, PadControl, [u8; 2]); 24] = [
    ("menu", PadControl::Menu, [0x1B, 0]),
    ("view", PadControl::View, [0x09, 0]),
    ("a", PadControl::A, [0x0D, 0x20]),
    ("b", PadControl::B, [0x08, 0]),
    ("x", PadControl::X, [b'X', 0]),
    ("y", PadControl::Y, [b'Y', 0]),
    ("up", PadControl::Up, [0x26, 0]),
    ("down", PadControl::Down, [0x28, 0]),
    ("left", PadControl::Left, [0x25, 0]),
    ("right", PadControl::Right, [0x27, 0]),
    ("lb", PadControl::LeftShoulder, [b'Q', 0]),
    ("rb", PadControl::RightShoulder, [b'E', 0]),
    ("ls", PadControl::LeftStick, [b'F', 0x10]),
    ("rs", PadControl::RightStick, [b'H', 0x04]),
    ("lt", PadControl::LeftTrigger, [b'Z', 0x02]),
    ("rt", PadControl::RightTrigger, [b'C', 0x01]),
    ("move_up", PadControl::LeftStickUp, [b'W', 0]),
    ("move_down", PadControl::LeftStickDown, [b'S', 0]),
    ("move_left", PadControl::LeftStickLeft, [b'A', 0]),
    ("move_right", PadControl::LeftStickRight, [b'D', 0]),
    ("look_up", PadControl::RightStickUp, [b'I', 0]),
    ("look_down", PadControl::RightStickDown, [b'K', 0]),
    ("look_left", PadControl::RightStickLeft, [b'J', 0]),
    ("look_right", PadControl::RightStickRight, [b'L', 0]),
];

/// Parses a `VICTORY_CONTROLS_FILE` payload using the same grammar as
/// `victory_hle::modules::gameinput::Controls::parse`.
///
/// Returns `(mouse_enabled, bound_keys)` where `bound_keys` lists every
/// gamepad control and its non-zero virtual keys in priority order.
#[cfg(any(windows, test))]
pub(super) fn parse_bound_keys(text: &str) -> (bool, Vec<(PadControl, Vec<u8>)>) {
    let mut mouse = true;
    let mut keys = CONTROL_DEFAULTS.map(|(_, _, pair)| pair);
    for line in text.lines() {
        let mut words = line.split_whitespace();
        let Some(name) = words.next() else { continue };
        if name == "mouse" {
            mouse = words.next() != Some("0");
        } else if let Some(index) = CONTROL_DEFAULTS.iter().position(|(n, ..)| *n == name) {
            let mut pair = [0u8; 2];
            for (slot, word) in pair.iter_mut().zip(words) {
                *slot = u8::from_str_radix(word, 16).unwrap_or(0);
            }
            keys[index] = pair;
        }
    }
    let bound = CONTROL_DEFAULTS
        .iter()
        .zip(keys)
        .map(|(&(_, control, _), pair)| {
            let active: Vec<u8> = pair.into_iter().filter(|&vk| vk != 0).collect();
            (control, active)
        })
        .collect();
    (mouse, bound)
}

/// Resolves `(mnk_enabled, pad_only)` from environment settings and the
/// optional `VICTORY_CONTROLS_FILE` contents, matching `victory-hle`'s
/// `mouse_look_active()` semantics plus explicit `VICTORY_CONTROLS=mnk|pad`.
#[cfg(any(windows, test))]
pub(super) fn resolve_controls_mode(
    controls_env: Option<&str>,
    controls_file_env: Option<&OsStr>,
    mouse_look_env: Option<&str>,
    controls_text: Option<&str>,
) -> (bool, bool) {
    if let Some(word) = controls_env.map(str::trim) {
        if word.eq_ignore_ascii_case("mnk")
            || word.eq_ignore_ascii_case("kbm")
            || word.eq_ignore_ascii_case("keyboard")
            || word.eq_ignore_ascii_case("kb")
        {
            return (true, false);
        }
        if word.eq_ignore_ascii_case("pad")
            || word.eq_ignore_ascii_case("gamepad")
            || word.eq_ignore_ascii_case("controller")
        {
            return (false, true);
        }
    }
    let opted_in = controls_file_env.is_some_and(|v| !v.is_empty())
        || mouse_look_env.is_some_and(|v| v.trim() == "1");
    if !opted_in {
        return (false, false);
    }
    let mouse_on = controls_text.is_none_or(|text| parse_bound_keys(text).0);
    (mouse_on, false)
}

/// Builds the 26-letter layout mapping (`A..=Z`) using `victory_game::pad::letter_in_layout`.
#[cfg(any(windows, test))]
pub(super) fn printed_letters_with(scan_to_vk: impl Fn(u32) -> u32) -> [u8; 26] {
    std::array::from_fn(|i| {
        let letter = b'A' + i as u8;
        victory_game::pad::letter_in_layout(letter, &scan_to_vk)
    })
}

/// Maps US letter scan codes to the letters printed on the active Windows keyboard layout.
#[cfg(windows)]
fn printed_letters() -> [u8; 26] {
    const MAPVK_VSC_TO_VK: u32 = 1;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetKeyboardLayout(id_thread: u32) -> isize;
        fn MapVirtualKeyExW(code: u32, map_type: u32, dwhkl: isize) -> u32;
    }
    // SAFETY: thread id 0 queries the current thread's active keyboard layout.
    let hkl = unsafe { GetKeyboardLayout(0) };
    printed_letters_with(|scan| {
        // SAFETY: `hkl` is the active thread layout handle returned above.
        unsafe { MapVirtualKeyExW(scan, MAPVK_VSC_TO_VK, hkl) }
    })
}

/// Whether an XInput gamepad is connected in any of the four host slots right
/// now. Probed lazily only when `VICTORY_PROMPTS=auto` reaches the XInput step
/// (an empty XInput slot can take several milliseconds to answer).
#[cfg(windows)]
fn xinput_pad_present() -> bool {
    use std::ffi::{c_char, c_void};

    #[repr(C)]
    struct XInputState {
        packet_number: u32,
        gamepad: [u8; 12],
    }
    const _: () = assert!(
        std::mem::size_of::<XInputState>() == 16 && std::mem::align_of::<XInputState>() == 4
    );
    type GetStateFn = unsafe extern "system" fn(u32, *mut XInputState) -> u32;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryA(name: *const c_char) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
        fn FreeLibrary(module: *mut c_void) -> i32;
    }

    for dll in [c"xinput1_4.dll", c"xinput9_1_0.dll"] {
        // SAFETY: NUL-terminated ASCII system DLL name.
        let module = unsafe { LoadLibraryA(dll.as_ptr()) };
        if module.is_null() {
            continue;
        }
        // SAFETY: `module` is live and `"XInputGetState"` is NUL-terminated.
        let proc = unsafe { GetProcAddress(module, c"XInputGetState".as_ptr()) };
        let present = if !proc.is_null() {
            // SAFETY: `XInputGetState` uses the Win32 `system` ABI matching `GetStateFn`.
            let get_state: GetStateFn = unsafe { std::mem::transmute(proc) };
            (0..4u32).any(|slot| {
                let mut state = XInputState {
                    packet_number: 0,
                    gamepad: [0; 12],
                };
                // SAFETY: `state` has exact `XINPUT_STATE` layout and alignment.
                unsafe { get_state(slot, &raw mut state) == 0 }
            })
        } else {
            false
        };
        // SAFETY: balanced with `LoadLibraryA` above.
        unsafe { FreeLibrary(module) };
        return present;
    }
    false
}

/// Reads `VICTORY_PROMPTS` and installs the build-checked button-prompt hook
/// when opted in. No-op when `VICTORY_PROMPTS` is unset, `0`, `off`, or `xbox`.
#[cfg(windows)]
pub(super) fn install_from_env(image: &victory_loader::LoadedImage, hash: &str) {
    let asked = prompts::asked_from_env();
    if asked == PromptsAsked::Xbox {
        return;
    }
    let controls_file = std::env::var_os("VICTORY_CONTROLS_FILE");
    let controls_text = (asked != PromptsAsked::Forced(Style::PlayStation))
        .then(|| {
            controls_file
                .as_deref()
                .filter(|p| !p.is_empty())
                .and_then(|p| std::fs::read_to_string(p).ok())
        })
        .flatten();
    let (mnk_enabled, pad_only) = if asked == PromptsAsked::Auto {
        let controls_env = std::env::var("VICTORY_CONTROLS").ok();
        let mouse_look_env = std::env::var("VICTORY_MOUSE_LOOK").ok();
        resolve_controls_mode(
            controls_env.as_deref(),
            controls_file.as_deref(),
            mouse_look_env.as_deref(),
            controls_text.as_deref(),
        )
    } else {
        (false, false)
    };
    let style = prompts::resolve_style(
        asked,
        mnk_enabled,
        pad_only,
        victory_hle::modules::gameinput::playstation_pad_present,
        xinput_pad_present,
    );
    let Some(style) = style else {
        return;
    };
    let label = match style {
        Style::PlayStation => "PlayStation symbols",
        Style::KeyCaps => "Keyboard key caps",
    };
    let Some(build) = victory_game::identify(hash) else {
        eprintln!("prompts        {label}: skipped (unknown build)");
        return;
    };
    if style == Style::KeyCaps {
        let _ = prompts::use_printed_letters(printed_letters());
        if let Some(text) = controls_text.as_deref() {
            let (_, bound) = parse_bound_keys(text);
            let _ = prompts::use_bound_keys(bound);
        }
    }
    // SAFETY: `image` is mapped and bound for the verified `build`, and no
    // title thread runs yet.
    match unsafe { prompts::hook::install(image, build.key_prompts, style) } {
        Ok(()) => println!("prompts        {label}: hook placed"),
        Err(refused) => eprintln!("prompts        {label}: {refused}"),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use victory_game::pad::PadControl;
    use victory_game::prompts::{PromptsAsked, Style, resolve_style};

    use super::{parse_bound_keys, printed_letters_with, resolve_controls_mode};

    #[test]
    fn parse_bound_keys_applies_overrides_and_mouse_flag() {
        let text = "a 20\nrt 01\nlt 02 5A\nlook_up 0\nmouse 0\nunknown 99\n";
        let (mouse, bound) = parse_bound_keys(text);
        assert!(!mouse);
        let keys = |control: PadControl| -> &[u8] {
            bound
                .iter()
                .find(|(c, _)| *c == control)
                .map(|(_, v)| v.as_slice())
                .unwrap()
        };
        assert_eq!(keys(PadControl::A), &[0x20]);
        assert_eq!(keys(PadControl::RightTrigger), &[0x01]);
        assert_eq!(keys(PadControl::LeftTrigger), &[0x02, b'Z']);
        assert_eq!(keys(PadControl::RightStickUp), &[] as &[u8]);
        // Untouched controls keep the stand-in pad defaults.
        assert_eq!(keys(PadControl::LeftStickUp), b"W");
    }

    #[test]
    fn controls_mode_respects_explicit_env_and_controls_file_mouse_setting() {
        assert_eq!(resolve_controls_mode(None, None, None, None), (false, false));
        assert_eq!(
            resolve_controls_mode(Some("mnk"), None, None, None),
            (true, false)
        );
        assert_eq!(
            resolve_controls_mode(Some(" PAD "), None, None, None),
            (false, true)
        );
        assert_eq!(
            resolve_controls_mode(None, Some(OsStr::new("controls.txt")), None, Some("a 20\n")),
            (true, false)
        );
        assert_eq!(
            resolve_controls_mode(
                None,
                Some(OsStr::new("controls.txt")),
                None,
                Some("mouse 0\na 20\n")
            ),
            (false, false)
        );
        assert_eq!(
            resolve_controls_mode(None, None, Some("1 "), None),
            (true, false)
        );
    }

    #[test]
    fn printed_letters_remaps_azerty_positions_and_preserves_other_letters() {
        let letters = printed_letters_with(|scan| match scan {
            0x10 => u32::from(b'A'),
            0x11 => u32::from(b'Z'),
            0x1E => u32::from(b'Q'),
            0x2C => u32::from(b'W'),
            _ => 0,
        });
        assert_eq!(letters[(b'W' - b'A') as usize], b'Z');
        assert_eq!(letters[(b'A' - b'A') as usize], b'Q');
        assert_eq!(letters[(b'Q' - b'A') as usize], b'A');
        assert_eq!(letters[(b'Z' - b'A') as usize], b'W');
        assert_eq!(letters[(b'M' - b'A') as usize], b'M');
    }

    #[test]
    fn unset_prompts_is_strictly_opt_in_and_skips_all_probes() {
        let style = resolve_style(
            PromptsAsked::Xbox,
            true,
            false,
            || panic!("playstation probe must not run when VICTORY_PROMPTS is unset/xbox"),
            || panic!("xinput probe must not run when VICTORY_PROMPTS is unset/xbox"),
        );
        assert_eq!(style, None);
        assert_eq!(
            resolve_style(PromptsAsked::Auto, true, false, || false, || true),
            Some(Style::KeyCaps)
        );
        assert_eq!(
            resolve_style(PromptsAsked::Auto, false, false, || true, || false),
            Some(Style::PlayStation)
        );
        assert_eq!(
            resolve_style(PromptsAsked::Auto, false, true, || false, || false),
            None
        );
    }
}
