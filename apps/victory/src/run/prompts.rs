//! Button-prompt wiring (`VICTORY_PROMPTS=auto|keys|playstation|nintendo|xbox`):
//! resolves the prompt style, feeds custom `VICTORY_CONTROLS_FILE` key bindings,
//! driving-context keycaps (`#920`), and the active Windows keyboard layout's
//! printed letters into `victory_game::prompts`, and installs the build-checked
//! UI movie hook.
//!
//! When `VICTORY_PROMPTS=auto`, installs live multi-style prompts via
//! `victory_game::prompts::hook::install_choice` (KeyCaps + PlayStation + stock
//! Xbox) so on-screen prompts switch live on the very next frame as the player
//! moves between keyboard/mouse, PlayStation, and Xbox controllers.
//!
//! Strictly opt-in: when `VICTORY_PROMPTS` is unset, empty, `0`, `off`, or
//! `xbox`, zero pad probes run and zero hooks are installed.

use std::ffi::OsStr;

use victory_game::pad::PadControl;
use victory_game::prompts::Style;
#[cfg(windows)]
use victory_game::prompts::{self, PromptsAsked};
use victory_hle::modules::gameinput::LastInput;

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

fn is_right_stick(control: PadControl) -> bool {
    matches!(
        control,
        PadControl::RightStickUp
            | PadControl::RightStickDown
            | PadControl::RightStickLeft
            | PadControl::RightStickRight
    )
}

/// Parses a `VICTORY_CONTROLS_FILE` payload using the same grammar as
/// `victory_hle::modules::gameinput::Controls::parse`.
///
/// Returns `(mouse_enabled, bound_keys)` where `bound_keys` lists every
/// gamepad control and its non-zero virtual keys in priority order. When mouse
/// look is enabled (`mouse` is not `0`), any right-stick direction still at its
/// default `I`/`J`/`K`/`L` binding is returned as an empty key list (`Vec::new()`)
/// so `victory_game::prompts` renders crisp directional vector mouse icons
/// instead of stock `(R)` or `I`/`J`/`K`/`L`.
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
        .map(|(&(_, control, default_pair), pair)| {
            if mouse && is_right_stick(control) && pair == default_pair {
                return (control, Vec::new());
            }
            let active: Vec<u8> = pair.into_iter().filter(|&vk| vk != 0).collect();
            (control, active)
        })
        .collect();
    (mouse, bound)
}

/// Ensures `bound` (from `victory_hle::modules::gameinput::bound_keys()`) has
/// explicit entries for the four directional Right Stick controls so
/// `victory_game::prompts` renders directional vector mouse icons when mouse
/// look is active (empty `Vec::new()`) or explicit rebound keys otherwise.
#[cfg(any(windows, test))]
pub(super) fn with_right_stick_mouse_icons(
    bound: &mut Vec<(PadControl, Vec<u8>)>,
    controls_text: Option<&str>,
    mnk_enabled: bool,
) {
    let rs_entries: Vec<(PadControl, Vec<u8>)> = if let Some(text) = controls_text {
        parse_bound_keys(text)
            .1
            .into_iter()
            .filter(|(c, _)| is_right_stick(*c))
            .collect()
    } else if mnk_enabled {
        [
            PadControl::RightStickUp,
            PadControl::RightStickDown,
            PadControl::RightStickLeft,
            PadControl::RightStickRight,
        ]
        .into_iter()
        .map(|c| (c, Vec::new()))
        .collect()
    } else {
        return;
    };
    for (control, keys) in rs_entries {
        if !bound.iter().any(|(c, _)| *c == control) {
            bound.push((control, keys));
        }
    }
}

/// Initial prompt look for `VICTORY_PROMPTS=auto` before any input event arrives:
/// PlayStation pad present -> PlayStation, XInput pad connected (or explicit
/// `VICTORY_CONTROLS=pad`) -> stock Xbox (`None`), mouse look / KBM active ->
/// KeyCaps, else stock Xbox (`None`) until first input switches it live.
#[cfg(any(windows, test))]
pub(super) fn auto_initial_style(
    playstation_pad: impl FnOnce() -> bool,
    xinput_pad: impl FnOnce() -> bool,
    mnk_enabled: bool,
    pad_only: bool,
) -> Option<Style> {
    if playstation_pad() {
        Some(Style::PlayStation)
    } else if pad_only || xinput_pad() {
        None
    } else if mnk_enabled {
        Some(Style::KeyCaps)
    } else {
        None
    }
}

/// Maps the latest deliberate input device to the active prompt look, falling
/// back to `at_start` before any input has occurred.
#[cfg(any(windows, test))]
pub(super) fn auto_pick_style(
    last: Option<LastInput>,
    at_start: Option<Style>,
) -> Option<Style> {
    match last {
        None => at_start,
        Some(LastInput::KeyboardMouse) => Some(Style::KeyCaps),
        Some(LastInput::PlayStationPad) => Some(Style::PlayStation),
        Some(LastInput::Pad) => None,
    }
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

/// Reads `VICTORY_PROMPTS` and installs the build-checked button-prompt hook
/// when opted in. No-op when `VICTORY_PROMPTS` is unset, `0`, `off`, or `xbox`.
#[cfg(windows)]
pub(super) fn install_from_env(image: &victory_loader::LoadedImage, hash: &str) {
    let asked = prompts::asked_from_env();
    if asked == PromptsAsked::Xbox {
        return;
    }
    let Some(build) = victory_game::identify(hash) else {
        eprintln!("prompts        skipped (unknown build)");
        return;
    };
    let controls_file = std::env::var_os("VICTORY_CONTROLS_FILE");
    let needs_keys = matches!(asked, PromptsAsked::Auto | PromptsAsked::Forced(Style::KeyCaps));
    let controls_text = needs_keys
        .then(|| {
            controls_file
                .as_deref()
                .filter(|p| !p.is_empty())
                .and_then(|p| std::fs::read_to_string(p).ok())
        })
        .flatten();
    let controls_env = std::env::var("VICTORY_CONTROLS").ok();
    let mouse_look_env = std::env::var("VICTORY_MOUSE_LOOK").ok();
    let (mnk_enabled, pad_only) = resolve_controls_mode(
        controls_env.as_deref(),
        controls_file.as_deref(),
        mouse_look_env.as_deref(),
        controls_text.as_deref(),
    );

    if needs_keys {
        let _ = prompts::use_printed_letters(printed_letters());
        prompts::use_driving_keys(victory_hle::modules::gameinput::driving_keys());
        let mut bound = victory_hle::modules::gameinput::bound_keys();
        with_right_stick_mouse_icons(&mut bound, controls_text.as_deref(), mnk_enabled);
        let _ = prompts::use_bound_keys(bound);
    }

    match asked {
        PromptsAsked::Auto => {
            let at_start = auto_initial_style(
                victory_hle::modules::gameinput::playstation_pad_present,
                victory_hle::modules::gameinput::xinput_connected,
                mnk_enabled,
                pad_only,
            );
            let pick: prompts::hook::Pick = Box::new(move || {
                auto_pick_style(victory_hle::modules::gameinput::last_input(), at_start)
            });
            // SAFETY: `image` is mapped and bound for the verified `build`, and
            // no title thread runs yet.
            match unsafe {
                prompts::hook::install_choice(
                    image,
                    build.key_prompts,
                    vec![Style::KeyCaps, Style::PlayStation],
                    pick,
                )
            } {
                Ok(()) => println!("prompts        live auto (KBM / PlayStation / Xbox): hook placed"),
                Err(refused) => eprintln!("prompts        live auto: {refused}"),
            }
        }
        PromptsAsked::Forced(style) => {
            let label = match style {
                Style::PlayStation => "PlayStation symbols",
                Style::Nintendo => "Nintendo labels",
                Style::KeyCaps => "Keyboard key caps",
            };
            // SAFETY: `image` is mapped and bound for the verified `build`, and
            // no title thread runs yet.
            match unsafe { prompts::hook::install(image, build.key_prompts, style) } {
                Ok(()) => println!("prompts        {label}: hook placed"),
                Err(refused) => eprintln!("prompts        {label}: {refused}"),
            }
        }
        PromptsAsked::Xbox => {}
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use victory_game::pad::PadControl;
    use victory_game::prompts::{PromptsAsked, Style, resolve_style};
    use victory_hle::modules::gameinput::LastInput;

    use super::{
        auto_initial_style, auto_pick_style, parse_bound_keys, printed_letters_with,
        resolve_controls_mode, with_right_stick_mouse_icons,
    };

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
        assert_eq!(keys(PadControl::RightStickDown), b"K");
    }

    #[test]
    fn parse_bound_keys_leaves_default_ijkl_right_stick_empty_for_vector_mouse_icons() {
        // Default mouse=1 with untouched I/J/K/L: all four RightStick* controls return
        // `Some((control, Vec::new()))` so `victory_game::prompts` renders crisp directional
        // vector mouse icons instead of stock `(R)`!
        let (mouse, bound) = parse_bound_keys("a 20\n");
        assert!(mouse);
        for control in [
            PadControl::RightStickUp,
            PadControl::RightStickDown,
            PadControl::RightStickLeft,
            PadControl::RightStickRight,
        ] {
            assert_eq!(
                bound
                    .iter()
                    .find(|(c, _)| *c == control)
                    .map(|(_, v)| v.as_slice()),
                Some(&[][..]),
                "{control:?} should carry an empty key list when mouse look is active"
            );
        }
        // Explicitly rebinding a right-stick direction to a non-default key keeps it.
        let (mouse2, bound2) = parse_bound_keys("mouse 1\nlook_up 26\n");
        assert!(mouse2);
        assert_eq!(
            bound2
                .iter()
                .find(|(c, _)| *c == PadControl::RightStickUp)
                .map(|(_, v)| v.as_slice()),
            Some(&[0x26][..])
        );
        assert_eq!(
            bound2
                .iter()
                .find(|(c, _)| *c == PadControl::RightStickDown)
                .map(|(_, v)| v.as_slice()),
            Some(&[][..])
        );
    }

    #[test]
    fn with_right_stick_mouse_icons_appends_empty_entries_when_mnk_is_active() {
        let mut bound = vec![(PadControl::A, vec![0x10])];
        with_right_stick_mouse_icons(&mut bound, None, true);
        for control in [
            PadControl::RightStickUp,
            PadControl::RightStickDown,
            PadControl::RightStickLeft,
            PadControl::RightStickRight,
        ] {
            assert_eq!(
                bound
                    .iter()
                    .find(|(c, _)| *c == control)
                    .map(|(_, v)| v.as_slice()),
                Some(&[][..])
            );
        }

        let mut bound_custom = vec![(PadControl::A, vec![0x10])];
        with_right_stick_mouse_icons(&mut bound_custom, Some("look_up 26\n"), true);
        assert_eq!(
            bound_custom
                .iter()
                .find(|(c, _)| *c == PadControl::RightStickUp)
                .map(|(_, v)| v.as_slice()),
            Some(&[0x26][..])
        );
        assert_eq!(
            bound_custom
                .iter()
                .find(|(c, _)| *c == PadControl::RightStickDown)
                .map(|(_, v)| v.as_slice()),
            Some(&[][..])
        );
    }

    #[test]
    fn forced_nintendo_style_resolves_cleanly() {
        use victory_game::prompts::parse_prompts_env;
        for val in ["nintendo", "switch", "switch-pro"] {
            assert_eq!(
                parse_prompts_env(Some(OsStr::new(val))),
                PromptsAsked::Forced(Style::Nintendo),
                "{val}"
            );
            assert_eq!(
                resolve_style(
                    PromptsAsked::Forced(Style::Nintendo),
                    true,
                    false,
                    || false,
                    || false,
                ),
                Some(Style::Nintendo)
            );
        }
    }

    #[test]
    fn auto_prompts_pick_initial_and_switch_live_by_last_input() {
        // PlayStation pad takes precedence and skips the XInput probe.
        assert_eq!(
            auto_initial_style(|| true, || panic!("xinput probe not needed"), true, false),
            Some(Style::PlayStation)
        );
        // XInput pad chooses stock Xbox (`None`) initially.
        assert_eq!(
            auto_initial_style(|| false, || true, true, false),
            None
        );
        // No pads + mouse look chooses KeyCaps initially.
        assert_eq!(
            auto_initial_style(|| false, || false, true, false),
            Some(Style::KeyCaps)
        );
        // Explicit pad-only mode skips XInput probe and chooses stock Xbox.
        assert_eq!(
            auto_initial_style(|| false, || panic!("xinput probe not needed"), false, true),
            None
        );
        // No pads and no mouse look defaults to stock Xbox until first input.
        assert_eq!(
            auto_initial_style(|| false, || false, false, false),
            None
        );

        // Live switching on every frame from `last_input()`.
        assert_eq!(
            auto_pick_style(None, Some(Style::PlayStation)),
            Some(Style::PlayStation)
        );
        assert_eq!(auto_pick_style(None, None), None);
        assert_eq!(
            auto_pick_style(Some(LastInput::KeyboardMouse), None),
            Some(Style::KeyCaps)
        );
        assert_eq!(
            auto_pick_style(Some(LastInput::PlayStationPad), Some(Style::KeyCaps)),
            Some(Style::PlayStation)
        );
        assert_eq!(
            auto_pick_style(Some(LastInput::Pad), Some(Style::PlayStation)),
            None
        );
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
