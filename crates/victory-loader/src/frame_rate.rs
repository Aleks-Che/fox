//! The frame rate a program is given (`VICTORY_FRAME_INTERVAL_MS`, off
//! without it): our frame clock ticks at that interval (`victory-gpu`'s
//! `frame`), and, with a title profile that has a `frame_rate` patch group
//! (`docs/title-profile-format.md`), the program is given the matching rate
//! through the group's `rate` and `sim_rate` values ([`sim_rate`]). Without
//! one the program keeps its own rate. The arithmetic below is the
//! console's frame-interval rule, for the log.

/// The switch: the interval in milliseconds our frame clock ticks at
/// (`victory-gpu`'s `frame`), 0 for no wait at all. `None` if unset or
/// malformed (said why).
pub fn asked_interval_ms() -> Option<f64> {
    let spec = std::env::var("VICTORY_FRAME_INTERVAL_MS").ok()?;
    let ms = parse_interval_ms(&spec);
    if ms.is_none() {
        eprintln!("VIctory: VICTORY_FRAME_INTERVAL_MS={spec}: expected milliseconds from 0 (no wait) to 1000");
    }
    ms
}

/// `16.667` â†’ 16.667; 0 is allowed (no wait), more than a second is not.
pub fn parse_interval_ms(spec: &str) -> Option<f64> {
    spec.trim().parse::<f64>().ok().filter(|ms| ms.is_finite() && (0.0..=1000.0).contains(ms))
}

/// The frame rate the title is given for an interval: `1000 / ms` rounded
/// (16.667 â†’ 60, 8.333 â†’ 120, 33.333 â†’ 30), 0 for no wait (the title's own
/// "no limit"). `VICTORY_TITLE_FPS=<rate>` gives it outright, `off` leaves the
/// title as it is (only our clock changes).
pub fn title_rate(interval_ms: f64, title_fps: Option<&str>) -> Option<u32> {
    match title_fps.map(str::trim) {
        Some("off") => None,
        Some(rate) => rate.parse::<u32>().ok().filter(|r| *r <= 1000),
        None if interval_ms <= 0.0 => Some(0),
        None => Some(((1000.0 / interval_ms).round() as u32).clamp(1, 1000)),
    }
}

/// The frame time a program derives from a rate, in microseconds
/// (single-precision division, truncated; 0 and 1000 or more being 1000).
pub fn title_frame_us(rate: u32) -> u32 {
    let clamped = if rate == 0 || rate >= 1000 { 1000 } else { rate };
    (1_000_000.0_f32 / clamped as f32) as u32
}

/// The frame interval asked of the console for a rate (`SetFrameIntervalX`),
/// in microseconds, on a display of 60 Hz (or 120 Hz): the display's rate
/// divided by `min(display / fps, 4)`, or 1 above the display's rate.
pub fn title_interval_us(rate: u32, display_120: bool) -> u32 {
    const TABLE: [[u32; 5]; 2] = [[16667, 16667, 33333, 50000, 66667], [8333, 8333, 16667, 25000, 33333]];
    let fps = (1_000_000.0_f32 / title_frame_us(rate) as f32) as u32 & 0xffff;
    let display = if display_120 { 120 } else { 60 };
    let index = if fps <= display { (display / fps.max(1)).min(4) } else { 1 };
    TABLE[usize::from(display_120)][index as usize]
}

/// The rate a program's shortest timer step is made of for `rate`: the same,
/// or 1000 for no limit (0).
pub fn sim_rate(rate: u32) -> u32 {
    if rate == 0 { 1000 } else { rate }
}

/// Bytes of a settings object worth dumping.
pub const SETTINGS_BYTES: usize = 0x400;

/// Where a program keeps a settings object, from the title profile's places
/// (`settings.root`, `settings.slot`, `settings.method`, `settings.offset`):
/// a pointer at `root` in the image, the object at +8 of what it points to,
/// whose method at vtable slot `slot` must be `method` in the image, and the
/// settings at `offset` of that object.
#[derive(Clone, Copy, Debug)]
pub struct SettingsPlace {
    pub root: usize,
    pub slot: usize,
    pub method: usize,
    pub offset: usize,
}

/// A settings object as it is now: its address and [`SETTINGS_BYTES`]
/// bytes, or `None` while the objects are not set up (or the method is not
/// the expected one). Read with `ReadProcessMemory`, which fails rather than
/// faults on memory not there.
///
/// # Safety
/// `base` and `size` are the title image's, mapped.
#[cfg(windows)]
pub unsafe fn settings_snapshot(base: usize, size: usize, place: SettingsPlace) -> Option<(usize, Vec<u8>)> {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    if place.root + 8 > size {
        return None;
    }
    let read = |at: usize, len: usize| -> Option<Vec<u8>> {
        let mut out = vec![0u8; len];
        let mut got = 0usize;
        // SAFETY: reads into `out`, of `len` bytes; the kernel checks `at`.
        let ok = unsafe { ReadProcessMemory(GetCurrentProcess(), at as *const _, out.as_mut_ptr().cast(), len, &mut got) };
        (ok != 0 && got == len).then_some(out)
    };
    let u64_at = |at: usize| read(at, 8).map(|b| u64::from_le_bytes(b.try_into().unwrap_or([0; 8])) as usize);
    let root = u64_at(base + place.root).filter(|&p| p != 0)?;
    let object = u64_at(root + 8).filter(|&p| p != 0)?;
    let vtable = u64_at(object).filter(|&p| p != 0)?;
    if u64_at(vtable + place.slot)? != base + place.method {
        return None;
    }
    let at = object + place.offset;
    Some((at, read(at, SETTINGS_BYTES)?))
}

/// One dump of the settings as text: a header line, then 16 bytes a line,
/// offset first, hexadecimal.
pub fn settings_text(label: &str, at: usize, bytes: &[u8]) -> String {
    let mut s = format!("# {label} at {at:#x}\n");
    for (i, row) in bytes.chunks(16).enumerate() {
        let hex: Vec<String> = row.iter().map(|b| format!("{b:02x}")).collect();
        s.push_str(&format!("{:04x}: {}\n", i * 16, hex.join(" ")));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intervals_and_rates() {
        assert_eq!(parse_interval_ms("16.667"), Some(16.667));
        assert_eq!(parse_interval_ms(" 0 "), Some(0.0));
        assert_eq!(parse_interval_ms("-1"), None);
        assert_eq!(parse_interval_ms("fast"), None);
        assert_eq!(parse_interval_ms("1001"), None);
        assert_eq!(title_rate(16.667, None), Some(60));
        assert_eq!(title_rate(8.333, None), Some(120));
        assert_eq!(title_rate(33.333, None), Some(30));
        assert_eq!(title_rate(0.0, None), Some(0));
        assert_eq!(title_rate(0.5, None), Some(1000));
        assert_eq!(title_rate(16.667, Some("off")), None);
        assert_eq!(title_rate(0.0, Some("90")), Some(90));
        assert_eq!(title_rate(0.0, Some("lots")), None);
    }

    /// The interval rule: 30 is 33,333 us on a 60 Hz display and on a
    /// 120 Hz one.
    #[test]
    fn the_titles_intervals() {
        assert_eq!(title_frame_us(30), 33333);
        assert_eq!(title_frame_us(60), 16666);
        assert_eq!(title_frame_us(0), 1000);
        assert_eq!(title_frame_us(5000), 1000);
        assert_eq!(title_interval_us(30, false), 33333);
        assert_eq!(title_interval_us(30, true), 33333);
        assert_eq!(title_interval_us(40, true), 25000);
        assert_eq!(title_interval_us(60, false), 16667);
        assert_eq!(title_interval_us(60, true), 16667);
        assert_eq!(title_interval_us(120, true), 8333);
        assert_eq!(title_interval_us(120, false), 16667);
        assert_eq!(title_interval_us(0, false), 16667);
        assert_eq!(title_interval_us(0, true), 8333);
        assert_eq!(title_interval_us(20, false), 50000);
    }


    #[test]
    fn no_limit_steps_at_1000() {
        assert_eq!(sim_rate(0), 1000);
        assert_eq!(sim_rate(60), 60);
    }
}
