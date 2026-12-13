//! Sony pads (DualShock 4, DualSense, DualSense Edge) over raw HID, for
//! titles whose gamepads come from XInput only. The report layouts, button
//! bits, hat values and the Bluetooth CRC follow the Linux kernel's
//! `hid-playstation` driver (GPL-2.0, as this repository's licence allows
//! porting facts from): input reports 0x01 (USB) and 0x11/0x31 (Bluetooth),
//! output reports 0x05/0x02 (USB) and 0x11/0x31 (Bluetooth).
//!
//! The parsing and the report building are plain functions over bytes, so
//! they are tested with synthetic reports. The device side (enumeration,
//! a reader thread per pad, rumble) is Windows-only and lives in
//! [`devices`].

use super::{
    A, B, DOWN, LEFT, LEFT_SHOULDER, LEFT_STICK, MENU, PadState, RIGHT, RIGHT_SHOULDER,
    RIGHT_STICK, UP, VIEW, X, Y,
};

/// Which Sony pad a report belongs to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Kind {
    Ds4,
    DualSense,
}

/// The pads we know, by their USB ids (Sony `0x054c`): DualShock 4 v1
/// (`0x05c4`), v2 (`0x09cc`), DS4 wireless USB adapter (`0x0ba0`), DualSense
/// (`0x0ce6`) and Edge (`0x0df2`).
pub(super) fn kind(vid: u16, pid: u16) -> Option<Kind> {
    if vid != 0x054c {
        return None;
    }
    match pid {
        0x05c4 | 0x09cc | 0x0ba0 => Some(Kind::Ds4),
        0x0ce6 | 0x0df2 => Some(Kind::DualSense),
        _ => None,
    }
}

impl Kind {
    /// Feature report carrying the pad's Bluetooth MAC address: `0x09` on
    /// DualSense (USB & BT), `0x12` on DualShock 4 (USB).
    #[cfg(any(windows, test))]
    pub(super) const fn pairing_feature(self) -> u8 {
        match self {
            Kind::DualSense => 0x09,
            Kind::Ds4 => 0x12,
        }
    }
}

/// The Bluetooth MAC address in a pairing feature report (`0x09` / `0x12`,
/// bytes `1..7`), `None` when too short or all zeros.
#[cfg(any(windows, test))]
fn mac_from_pairing(pairing: &[u8]) -> Option<[u8; 6]> {
    let mac: [u8; 6] = pairing.get(1..7)?.try_into().ok()?;
    (mac != [0; 6]).then_some(mac)
}

/// The Bluetooth MAC address from the serial string Windows gives a Bluetooth
/// HID device (12 hex digits, MSB first, separators allowed), returned in
/// pairing-report byte order (LSB first).
#[cfg(any(windows, test))]
fn serial_mac(serial: &str) -> Option<[u8; 6]> {
    let digits: Vec<u8> = serial
        .bytes()
        .filter(|c| !matches!(c, b':' | b'-'))
        .map(|c| char::from(c).to_digit(16).map(|d| d as u8))
        .collect::<Option<_>>()?;
    if digits.len() != 12 {
        return None;
    }
    let mut mac = [0u8; 6];
    for (byte, pair) in mac.iter_mut().rev().zip(digits.chunks(2)) {
        *byte = (pair[0] << 4) | pair[1];
    }
    (mac != [0; 6]).then_some(mac)
}

/// The DualShock 4 wireless USB adapter's report while no pad is paired with
/// it: bit 2 of byte 31 of its 64-byte USB report (`hid-sony`).
#[cfg(any(windows, test))]
fn dongle_empty(report: &[u8]) -> bool {
    report.len() >= 64 && report[0] == 0x01 && report[31] & 0x04 != 0
}

/// Windows can expose Bluetooth HID interfaces under the HID service UUID
/// without including the enumerator name in the path.
#[cfg(any(windows, test))]
fn bluetooth_path(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    path.contains("bthenum") || path.contains("{00001124-0000-1000-8000-00805f9b34fb}")
}

/// The CRC-32 of the bytes (IEEE, reflected, init `0xFFFFFFFF`, final xor).
fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    crc
}

/// The plain CRC-32 of `data` (only the tests use it, against the standard check value).
#[cfg(test)]
fn crc32(data: &[u8]) -> u32 {
    !crc32_update(0xFFFF_FFFF, data)
}

/// The signed CRC of a Bluetooth report: the kernel seeds the CRC with one
/// byte (`0xA1` input, `0xA2` output) before the report's own bytes, and
/// stores the result little-endian in the report's last four bytes.
fn signed_crc(seed: u8, data: &[u8]) -> u32 {
    let crc = crc32_update(0xFFFF_FFFF, &[seed]);
    !crc32_update(crc, data)
}

/// The hat switch's value as the console's d-pad bits: 0 is up, then
/// clockwise to 7 (up-left); 8 and above is neutral.
fn hat(value: u8) -> u32 {
    match value {
        0 => UP,
        1 => UP | RIGHT,
        2 => RIGHT,
        3 => DOWN | RIGHT,
        4 => DOWN,
        5 => DOWN | LEFT,
        6 => LEFT,
        7 => UP | LEFT,
        _ => 0,
    }
}

/// A stick's byte (0 to 255, 128 centred) as -1 to 1; `up` flips the axis,
/// whose report value grows downwards.
fn stick(value: u8, up: bool) -> f32 {
    let v = (f32::from(value) - 128.0) / 127.0;
    if up { -v } else { v }.clamp(-1.0, 1.0)
}

/// The buttons common to both pads: `b0`'s high nibble (square, cross,
/// circle, triangle), `b1` (shoulders, trigger buttons, share/create,
/// options, stick clicks), the hat in `b0`'s low nibble, and the touchpad
/// click in `b2`, which reads as View: titles bind their map to it, as the
/// PlayStation layout does. The PS home button has no console bit and is
/// dropped.
fn buttons(b0: u8, b1: u8, b2: u8) -> u32 {
    let mut all = hat(b0 & 0xF);
    for (bit, button) in [
        (0x10, X), // square
        (0x20, A), // cross
        (0x40, B), // circle
        (0x80, Y), // triangle
    ] {
        if b0 & bit != 0 {
            all |= button;
        }
    }
    for (bit, button) in [
        (0x01, LEFT_SHOULDER),
        (0x02, RIGHT_SHOULDER),
        (0x10, VIEW), // share / create
        (0x20, MENU), // options
        (0x40, LEFT_STICK),
        (0x80, RIGHT_STICK),
    ] {
        if b1 & bit != 0 {
            all |= button;
        }
    }
    if b2 & 0x02 != 0 {
        all |= VIEW; // the touchpad click
    }
    all
}

/// One input report as a pad reading, `None` when the report is not one of
/// ours (another report id, too short, or a Bluetooth CRC that does not
/// match). The DualShock's minimal Bluetooth report (0x01, 10 bytes, sent
/// before the calibration feature read switches the pad to 0x11) carries no
/// triggers: they read 0.
pub(super) fn parse(kind: Kind, bt: bool, data: &[u8]) -> Option<PadState> {
    // Where the common bytes start, and where the triggers and buttons lie
    // within them: the DualShock has buttons then triggers, the DualSense
    // triggers, a sequence byte, then buttons.
    // Windows pads simple Bluetooth reports to the device's maximum input length.
    // Report 0x01 therefore needs the transport to tell its layout from USB.
    let (common, triggers, b0) = match kind {
        Kind::Ds4 => match data.first()? {
            0x01 if !bt && data.len() >= 64 => (1, 7, 4), // USB: x y rx ry b0 b1 b2 z rz
            0x01 if data.len() >= 10 => return parse_minimal_ds4(data),
            0x11 if data.len() >= 78 => {
                if signed_crc(0xA1, &data[..74])
                    != u32::from_le_bytes(data[74..78].try_into().ok()?)
                {
                    return None;
                }
                (3, 7, 4) // Bluetooth: two reserved bytes after the id
            }
            _ => return None,
        },
        Kind::DualSense => match data.first()? {
            0x01 if !bt && data.len() >= 64 => (1, 4, 7), // USB: x y rx ry z rz seq b0 b1 b2 b3
            0x01 if bt && data.len() >= 10 => (1, 7, 4), // simple Bluetooth: x y rx ry b0 b1 b2 z rz
            0x31 if data.len() >= 78 => {
                if signed_crc(0xA1, &data[..74])
                    != u32::from_le_bytes(data[74..78].try_into().ok()?)
                {
                    return None;
                }
                (2, 4, 7) // Bluetooth: one reserved byte after the id
            }
            _ => return None,
        },
    };
    let c = &data[common..];
    Some(PadState {
        buttons: buttons(c[b0], c[b0 + 1], c[b0 + 2]),
        left_trigger: f32::from(c[triggers]) / 255.0,
        right_trigger: f32::from(c[triggers + 1]) / 255.0,
        left_x: stick(c[0], false),
        left_y: stick(c[1], true),
        right_x: stick(c[2], false),
        right_y: stick(c[3], true),
    })
}

/// The DualShock's minimal Bluetooth report: sticks and buttons only.
fn parse_minimal_ds4(data: &[u8]) -> Option<PadState> {
    let c = &data[1..];
    Some(PadState {
        buttons: buttons(c[4], c[5], c[6]),
        left_x: stick(c[0], false),
        left_y: stick(c[1], true),
        right_x: stick(c[2], false),
        right_y: stick(c[3], true),
        ..Default::default()
    })
}

/// An output report setting the two motors (0 to 255 each), for the pad's
/// bus. Bluetooth reports carry the signed CRC; the DualShock's also says
/// how often to report (4 ms, as USB) and that HID data and a CRC follow;
/// the DualSense's carries a sequence number that turns over 0 to 15.
pub(super) fn rumble(kind: Kind, bt: bool, left: u8, right: u8, seq: u8) -> Vec<u8> {
    let mut data = match (kind, bt) {
        (Kind::Ds4, false) => {
            let mut d = vec![0u8; 32];
            d[0] = 0x05;
            d[1] = 0x01; // motor speeds valid
            d[4] = right;
            d[5] = left;
            d
        }
        (Kind::Ds4, true) => {
            let mut d = vec![0u8; 78];
            d[0] = 0x11;
            d[1] = 0x80 | 0x40 | 4; // HID data, CRC, 4 ms poll
            d[3] = 0x01;
            d[6] = right;
            d[7] = left;
            d
        }
        (Kind::DualSense, false) => {
            let mut d = vec![0u8; 63];
            d[0] = 0x02;
            d[1] = 0x02 | 0x01; // classic haptics, motor speeds valid
            d[3] = right;
            d[4] = left;
            d
        }
        (Kind::DualSense, true) => {
            let mut d = vec![0u8; 78];
            d[0] = 0x31;
            d[1] = (seq & 0xF) << 4;
            d[2] = 0x10; // the tag the pad asks for
            d[3] = 0x02 | 0x01;
            d[5] = right;
            d[6] = left;
            d
        }
    };
    if bt {
        let crc = signed_crc(0xA2, &data[..data.len() - 4]).to_le_bytes();
        let n = data.len();
        data[n - 4..].copy_from_slice(&crc);
    }
    data
}

/// Keep the HID device already assigned to this host slot. Otherwise take the
/// first unassigned device. Store the slot on the device so removing a reader
/// from the list cannot transfer its slot to the next device.
#[cfg(any(windows, test))]
fn claim_slot<'a>(
    owners: impl Iterator<Item = &'a mut Option<usize>>,
    slot: usize,
) -> Option<usize> {
    let mut first_free = None;
    for (index, owner) in owners.enumerate() {
        if *owner == Some(slot) {
            return Some(index);
        }
        if owner.is_none() && first_free.is_none() {
            first_free = Some((index, owner));
        }
    }
    let (index, owner) = first_free?;
    *owner = Some(slot);
    Some(index)
}

/// The pads' device side: background HID scan thread, USB+BT MAC twin
/// deduplication, asleep BT rejection, one reader thread per pad, rumble,
/// DualSense/DS4 adaptive triggers, light bar, 5-LED player indicators, and
/// touchpad gestures (including world-map pan/pinch).
#[cfg(windows)]
pub(super) mod devices {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
        DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_DEVICE_INTERFACE_DATA,
        SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiDestroyDeviceInfoList,
        SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
    };
    use windows_sys::Win32::Devices::HumanInterfaceDevice::{
        GUID_DEVINTERFACE_HID, HIDD_ATTRIBUTES, HIDP_CAPS, HIDP_STATUS_SUCCESS,
        HidD_FreePreparsedData, HidD_GetAttributes, HidD_GetFeature, HidD_GetPreparsedData,
        HidD_GetSerialNumberString, HidD_SetOutputReport, HidP_GetCaps,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
        INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        ReadFile, WriteFile,
    };
    use windows_sys::Win32::System::IO::{
        CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED,
    };
    use windows_sys::Win32::System::Threading::CreateEventW;

    use super::super::{Motors, playstation, touchpad};
    use super::{
        Kind, PadState, bluetooth_path, claim_slot, dongle_empty, kind, mac_from_pairing, parse,
        serial_mac,
    };

    /// How often the background HID scan thread checks for new/removed Sony pads.
    const ENUM_EVERY: Duration = Duration::from_secs(1);
    /// A reading older than this is a pad that stopped reporting (asleep or
    /// gone): the slot reads empty until a fresh one arrives.
    const STALE_MS: u128 = 500;
    /// Overlapped HID read timeout before probing whether a Bluetooth pad is still alive.
    const QUIET_MS: u32 = 500;
    /// Maximum wait for an overlapped HID output report write.
    const WRITE_MS: u32 = 100;

    #[derive(Default)]
    struct PadShared {
        state: Option<(PadState, Instant)>,
        touch_pulse: Option<(u32, Instant)>,
        rumble: Motors,
        slot: Option<usize>,
    }

    struct ActiveHandle {
        id: u64,
        handle: usize,
        path: String,
        mac: Option<[u8; 6]>,
        slot: Option<usize>,
        shared: Arc<Mutex<PadShared>>,
        alive: Arc<AtomicBool>,
        releasing: bool,
    }

    /// Open HID handles whose reader threads are still running, owned by the
    /// background scan thread and queried non-blockingly by `Pads`.
    static ACTIVE_HANDLES: Mutex<Vec<ActiveHandle>> = Mutex::new(Vec::new());
    /// Device paths already recognized as a second transport (USB vs BT) for an
    /// open MAC address so we don't re-open and probe them every second; pruned
    /// automatically when the path leaves or the primary transport disconnects.
    static TWINS: Mutex<Vec<(String, [u8; 6])>> = Mutex::new(Vec::new());
    static RELEASED: Condvar = Condvar::new();
    static NEXT_PAD_ID: AtomicU64 = AtomicU64::new(1);

    fn active_handles() -> std::sync::MutexGuard<'static, Vec<ActiveHandle>> {
        ACTIVE_HANDLES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn twins() -> std::sync::MutexGuard<'static, Vec<(String, [u8; 6])>> {
        TWINS.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The lengths Windows gives this device's input, feature and output
    /// reports (its top-level collection's), 0 for one that could not be read.
    fn report_lengths(handle: HANDLE) -> (usize, usize, usize) {
        let mut data = 0;
        // SAFETY: our open handle and a writable out value.
        if !unsafe { HidD_GetPreparsedData(handle, &mut data) } {
            return (0, 0, 0);
        }
        let mut caps = HIDP_CAPS::default();
        // SAFETY: the data obtained above, released after its last use.
        let status = unsafe { HidP_GetCaps(data, &mut caps) };
        // SAFETY: the data HidD_GetPreparsedData gave, not used after this.
        unsafe { HidD_FreePreparsedData(data) };
        if status != HIDP_STATUS_SUCCESS {
            return (0, 0, 0);
        }
        (
            usize::from(caps.InputReportByteLength),
            usize::from(caps.FeatureReportByteLength),
            usize::from(caps.OutputReportByteLength),
        )
    }

    /// Whether a pad is connected over Bluetooth.
    pub(super) fn bluetooth(path: &str, input_len: usize) -> bool {
        bluetooth_path(path) || input_len > 64
    }

    /// `report` as long as Windows wants an output report to be (zeros
    /// after the pad's own bytes, the Bluetooth CRC stays where it is).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn padded(mut report: Vec<u8>, output_len: usize) -> Vec<u8> {
        if report.len() < output_len {
            report.resize(output_len, 0);
        }
        report
    }

    /// Stops rumble motors and releases DualSense adaptive triggers (`0x05`) on
    /// every open Sony pad before process exit. Safe and idempotent when called
    /// repeatedly or before any Sony pad was ever opened.
    pub(in crate::modules::gameinput) fn stop_all() -> bool {
        playstation::begin_release();
        let deadline = Instant::now() + Duration::from_millis(250);
        let mut handles = active_handles();
        if handles.is_empty() {
            return false;
        }
        let cancel_waiting = |handles: &mut Vec<ActiveHandle>| {
            for entry in handles.iter_mut() {
                entry.alive.store(false, Ordering::Relaxed);
                entry
                    .shared
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .rumble = Motors::default();
                if !entry.releasing {
                    // SAFETY: `entry.handle` remains open until its reader removes it under this lock.
                    unsafe { CancelIoEx(entry.handle as HANDLE, std::ptr::null()) };
                }
            }
        };
        cancel_waiting(&mut handles);
        while !handles.is_empty() {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let step = left.min(Duration::from_millis(50));
            let (guard, wait_result) = RELEASED
                .wait_timeout(handles, step)
                .unwrap_or_else(PoisonError::into_inner);
            handles = guard;
            if wait_result.timed_out() && !handles.is_empty() {
                cancel_waiting(&mut handles);
            }
        }
        true
    }

    /// Starts the dedicated background Sony HID scanner thread once so `SetupDi`
    /// enumeration, `CreateFileW`, and feature report probes never stall the
    /// 8 ms GameInput poll thread.
    fn ensure_scan_thread() {
        static STARTED: OnceLock<()> = OnceLock::new();
        STARTED.get_or_init(|| {
            let _ = std::thread::Builder::new()
                .name("victory-hid-scan".into())
                .spawn(|| {
                    while !playstation::is_releasing() {
                        scan_once();
                        std::thread::sleep(ENUM_EVERY);
                    }
                });
        });
    }

    #[derive(Default)]
    pub(in crate::modules::gameinput) struct Pads;

    impl Pads {
        /// The pad in `slot`, `None` while the slot is empty. Reads purely from
        /// shared memory updated by the background reader threads (zero HID I/O
        /// or device enumeration on the poll thread).
        pub(in crate::modules::gameinput) fn pad(&mut self, slot: usize) -> Option<PadState> {
            ensure_scan_thread();
            let shared = {
                let mut handles = active_handles();
                let index = claim_slot(handles.iter_mut().map(|h| &mut h.slot), slot)?;
                Arc::clone(&handles[index].shared)
            };
            let mut s = shared.lock().unwrap_or_else(PoisonError::into_inner);
            s.slot = Some(slot);
            let (mut state, at) = s.state?;
            if at.elapsed().as_millis() > STALE_MS {
                return None;
            }
            if let Some((buttons, expires)) = s.touch_pulse
                && Instant::now() < expires
            {
                state.buttons |= buttons;
            }
            Some(state)
        }

        /// An XInput device has taken this slot; the HID device can move to a free one.
        pub(in crate::modules::gameinput) fn release_slot(&mut self, slot: usize) {
            let shared = {
                let mut handles = active_handles();
                handles
                    .iter_mut()
                    .find(|h| h.slot == Some(slot))
                    .map(|h| {
                        h.slot = None;
                        Arc::clone(&h.shared)
                    })
            };
            if let Some(shared) = shared {
                shared
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .slot = None;
            }
        }

        /// Releases every claimed HID slot (e.g. when `HidPadsMode::Auto` stands
        /// aside for an active XInput remapper) and zeroes their pending rumble.
        pub(in crate::modules::gameinput) fn release_all_slots(&mut self) {
            let shareds: Vec<Arc<Mutex<PadShared>>> = {
                let mut handles = active_handles();
                handles
                    .iter_mut()
                    .filter_map(|h| {
                        h.slot.take()?;
                        Some(Arc::clone(&h.shared))
                    })
                    .collect()
            };
            for shared in shareds {
                let mut s = shared.lock().unwrap_or_else(PoisonError::into_inner);
                s.slot = None;
                s.rumble = Motors::default();
            }
        }

        /// Motor speeds (`low` = heavy left, `high` = light right, 0..=65535) to
        /// the pad in `slot`; the pad's reader thread writes the report asynchronously.
        pub(in crate::modules::gameinput) fn rumble(&mut self, slot: usize, motors: Motors) {
            rumble_slot(slot, motors);
        }
    }

    /// Reads every currently active, non-stale Sony HID pad into `out` as
    /// `(pad_id, state)` without blocking on device enumeration or HID I/O.
    /// Assigns sequential slot indices (`0..`) so DualSense 5-LED player
    /// indicators track each connected controller accurately.
    pub(in crate::modules::gameinput) fn pads_into(out: &mut Vec<(u64, PadState)>) {
        ensure_scan_thread();
        out.clear();
        let snapshot: Vec<(u64, Arc<Mutex<PadShared>>)> = {
            let handles = active_handles();
            handles
                .iter()
                .filter(|h| h.alive.load(Ordering::Relaxed))
                .map(|h| (h.id, Arc::clone(&h.shared)))
                .collect()
        };
        let now = Instant::now();
        for (idx, (id, shared)) in snapshot.into_iter().enumerate() {
            let mut s = shared.lock().unwrap_or_else(PoisonError::into_inner);
            if s.slot.is_none() {
                s.slot = Some(idx);
            }
            let Some((mut state, at)) = s.state else {
                continue;
            };
            if at.elapsed().as_millis() > STALE_MS {
                continue;
            }
            if let Some((buttons, expires)) = s.touch_pulse
                && now < expires
            {
                state.buttons |= buttons;
            }
            out.push((id, state));
        }
    }

    /// Sets generation-tagged motor speeds on the active Sony HID pad identified
    /// by `id` (used by single-controller `MotorTarget::PlayStation` routing).
    pub(in crate::modules::gameinput) fn rumble_id(id: u64, motors: Motors) {
        let shared = {
            let handles = active_handles();
            handles
                .iter()
                .find(|h| h.id == id && h.alive.load(Ordering::Relaxed))
                .map(|h| Arc::clone(&h.shared))
        };
        if let Some(shared) = shared {
            shared
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .rumble = motors;
        }
    }

    /// Sets motor speeds on the active Sony HID pad currently mapped to `slot`
    /// without needing to lock the GameInput `Source`.
    pub(in crate::modules::gameinput) fn rumble_slot(slot: usize, motors: Motors) {
        let shared = {
            let handles = active_handles();
            handles
                .iter()
                .find(|h| h.slot == Some(slot) && h.alive.load(Ordering::Relaxed))
                .map(|h| Arc::clone(&h.shared))
        };
        if let Some(shared) = shared {
            shared
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .rumble = motors;
        }
    }

    /// Returns `true` if `slot` is currently claimed by an active Sony HID pad.
    pub(in crate::modules::gameinput) fn slot_is_playstation(slot: usize) -> bool {
        active_handles()
            .iter()
            .any(|h| h.slot == Some(slot) && h.alive.load(Ordering::Relaxed))
    }

    fn enumerate_sony_paths() -> Vec<String> {
        let mut paths = Vec::new();
        // SAFETY: the HID interface class, present devices only.
        let set = unsafe {
            SetupDiGetClassDevsW(
                &GUID_DEVINTERFACE_HID,
                std::ptr::null(),
                std::ptr::null_mut(),
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
        };
        if set == INVALID_HANDLE_VALUE as isize {
            return paths;
        }
        for index in 0.. {
            let mut iface = SP_DEVICE_INTERFACE_DATA {
                cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..Default::default()
            };
            // SAFETY: the set and a sized interface datum.
            if unsafe {
                SetupDiEnumDeviceInterfaces(
                    set,
                    std::ptr::null(),
                    &GUID_DEVINTERFACE_HID,
                    index,
                    &mut iface,
                )
            } == 0
            {
                break;
            }
            let Some(path) = path_of(set, &iface) else {
                continue;
            };
            if path.to_ascii_lowercase().contains("054c") {
                paths.push(path);
            }
        }
        // SAFETY: the set we made.
        unsafe { SetupDiDestroyDeviceInfoList(set) };
        paths
    }

    /// Background scan pass: prunes stale twin entries, opens newly awake Sony
    /// pads with USB+BT MAC deduplication, and keeps `CONNECTED_NOW` synced.
    fn scan_once() {
        if playstation::is_releasing() {
            return;
        }
        let paths = enumerate_sony_paths();
        {
            let handles = active_handles();
            // A twin whose primary transport went away can now open seamlessly.
            twins().retain(|(path, mac)| {
                paths.contains(path) && handles.iter().any(|h| h.mac == Some(*mac))
            });
        }
        for path in paths {
            if playstation::is_releasing() {
                return;
            }
            if active_handles().iter().any(|h| h.path == path)
                || twins().iter().any(|(twin, _)| *twin == path)
            {
                continue;
            }
            open_and_register(&path);
        }
        // Keep `CONNECTED_NOW` strictly synced to actually open/awake pads.
        let open_count = active_handles().len();
        playstation::on_pad_count_changed(open_count);
    }

    /// Writes one HID output report using overlapped `WriteFile` (with `WRITE_MS`
    /// timeout) and falls back to `HidD_SetOutputReport` if the driver immediately
    /// rejects `WriteFile`.
    fn write_report(handle: HANDLE, event: HANDLE, report: &[u8]) -> bool {
        if !event.is_null() {
            // SAFETY: plain zeroed OVERLAPPED with our manual-reset event.
            let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
            overlapped.hEvent = event;
            let mut put = 0u32;
            // SAFETY: `report` and `overlapped` outlive the I/O (awaited or cancelled below).
            let started = unsafe {
                WriteFile(
                    handle,
                    report.as_ptr(),
                    report.len() as u32,
                    std::ptr::null_mut(),
                    &mut overlapped,
                )
            };
            // SAFETY: plain query.
            if started != 0 || unsafe { GetLastError() } == ERROR_IO_PENDING {
                // SAFETY: overlapped write initiated above.
                if unsafe { GetOverlappedResultEx(handle, &overlapped, &mut put, WRITE_MS, 0) } != 0
                {
                    return true;
                }
                // SAFETY: cancel and wait so nothing touches `report` or `overlapped` after return.
                unsafe {
                    CancelIoEx(handle, &overlapped);
                    GetOverlappedResult(handle, &overlapped, &mut put, 1);
                }
                return false;
            }
        }
        // SAFETY: open handle and report sized for the device.
        unsafe { HidD_SetOutputReport(handle, report.as_ptr().cast(), report.len() as u32) }
    }

    /// Requests the calibration feature report that switches a Bluetooth pad
    /// to its full input reports (`0x31` on DualSense, `0x11` on DualShock 4)
    /// and verifies an idle Bluetooth pad is still awake.
    fn request_full_reports(handle: HANDLE, kind: Kind, feature_len: usize) -> bool {
        let candidates: &[(u8, usize)] = match kind {
            Kind::Ds4 => &[(0x02, 37), (0x05, 41)],
            Kind::DualSense => &[(0x05, 41), (0x20, 64)],
        };
        for &(id, min_len) in candidates {
            let len = min_len.max(feature_len);
            let mut feature = vec![0u8; len];
            feature[0] = id;
            // SAFETY: open handle and writable feature buffer of length `len`.
            if unsafe { HidD_GetFeature(handle, feature.as_mut_ptr().cast(), len as u32) } {
                return true;
            }
        }
        false
    }

    /// Reads the pad's Bluetooth MAC address for USB+BT twin deduplication:
    /// feature `0x09` on DualSense (USB/BT), feature `0x12` on DS4 USB, and
    /// `HidD_GetSerialNumberString` on DS4 BT.
    fn read_mac(handle: HANDLE, kind: Kind, bt: bool, feature_len: usize) -> Option<[u8; 6]> {
        if kind == Kind::Ds4 && bt {
            let mut serial = [0u16; 128];
            // SAFETY: open HID handle and writable wide-string buffer of exact byte length.
            let ok = unsafe {
                HidD_GetSerialNumberString(
                    handle,
                    serial.as_mut_ptr().cast(),
                    std::mem::size_of_val(&serial) as u32,
                )
            };
            let end = serial.iter().position(|&c| c == 0).unwrap_or(serial.len());
            return ok
                .then(|| serial_mac(&String::from_utf16_lossy(&serial[..end])))
                .flatten();
        }
        let len = feature_len.max(16);
        let mut buf = vec![0u8; len];
        buf[0] = kind.pairing_feature();
        // SAFETY: open HID handle and writable feature buffer of length `len`.
        let ok = unsafe { HidD_GetFeature(handle, buf.as_mut_ptr().cast(), len as u32) };
        ok.then(|| mac_from_pairing(&buf)).flatten()
    }

    /// The device path of one interface, `None` when it cannot be read.
    fn path_of(set: isize, iface: &SP_DEVICE_INTERFACE_DATA) -> Option<String> {
        let mut needed = 0u32;
        // SAFETY: sizing call with a null buffer.
        unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                set,
                iface,
                std::ptr::null_mut(),
                0,
                &mut needed,
                std::ptr::null_mut(),
            )
        };
        if needed == 0 {
            return None;
        }
        // A u32 buffer: the detail starts with a u32 and must be aligned.
        let mut buf = vec![0u32; needed as usize / 4 + 2];
        // SAFETY: the buffer is sized for the detail the call writes.
        let detail = buf.as_mut_ptr().cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
        unsafe {
            (*detail).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32
        };
        // SAFETY: the sized buffer and detail.
        if unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                set,
                iface,
                detail,
                needed,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        } == 0
        {
            return None;
        }
        // SAFETY: the path the call wrote, a wide string at the detail's end.
        let path = unsafe { (*detail).DevicePath.as_ptr() };
        let len = (0..).take_while(|&i| unsafe { *path.add(i) } != 0).count();
        // SAFETY: the path's own bytes, just measured.
        Some(String::from_utf16_lossy(unsafe {
            std::slice::from_raw_parts(path, len)
        }))
    }

    /// Removes pad `id` from [`ACTIVE_HANDLES`], wakes any waiting [`stop_all`],
    /// and notifies [`playstation`] when the last open pad disconnects.
    fn unregister_pad(id: u64) {
        let remaining = {
            let mut handles = active_handles();
            handles.retain(|e| e.id != id);
            let count = handles.len();
            RELEASED.notify_all();
            count
        };
        playstation::on_pad_count_changed(remaining);
    }

    /// Opens one Sony HID device, probes asleep BT pads *before* registering,
    /// deduplicates USB+BT twins by MAC address, and spawns its reader thread.
    fn open_and_register(path: &str) {
        let wide: Vec<u16> = path.encode_utf16().chain([0]).collect();
        // SAFETY: null-terminated path; overlapped I/O so reads/writes time out cleanly.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return;
        }
        let mut attrs = HIDD_ATTRIBUTES {
            Size: std::mem::size_of::<HIDD_ATTRIBUTES>() as u32,
            ..Default::default()
        };
        // SAFETY: our handle and a sized attributes block.
        let ok = unsafe { HidD_GetAttributes(handle, &mut attrs) };
        let kind = ok.then(|| kind(attrs.VendorID, attrs.ProductID)).flatten();
        let Some(kind) = kind else {
            unsafe { CloseHandle(handle) };
            return;
        };
        let dongle = attrs.ProductID == playstation::DONGLE_PID;
        let (input_len, feature_len, output_len) = report_lengths(handle);
        let bt = bluetooth(path, input_len);
        let sony = playstation::Sony::from(kind);

        // P0 fix: a paired-but-asleep Bluetooth pad (or empty DS4 dongle) is still
        // listed by SetupDi but does not answer feature probes. Close and skip it
        // BEFORE registering or calling `playstation::on_pad_connected()` so it
        // never flips an active Xbox pad onto PS5 curves.
        if (bt || dongle) && !request_full_reports(handle, kind, feature_len) {
            tracing::debug!(
                path,
                ?kind,
                bt,
                dongle,
                "Sony HID pad listed but not answering; skipping"
            );
            unsafe { CloseHandle(handle) };
            return;
        }

        // P0 fix: read Bluetooth MAC address and deduplicate USB+BT twins.
        let mac = read_mac(handle, kind, bt, feature_len);
        if bt {
            // One initial zero output report starts Bluetooth reporting on DualSense/DS4.
            let init = playstation::output_report(
                sony,
                true,
                output_len,
                0,
                0,
                playstation::Triggers::default(),
                None,
                None,
                0,
            );
            // SAFETY: open handle and buffer sized to `output_len`.
            let _ = unsafe { HidD_SetOutputReport(handle, init.as_ptr().cast(), init.len() as u32) };
        }

        let id = NEXT_PAD_ID.fetch_add(1, Ordering::Relaxed);
        let shared = Arc::new(Mutex::new(PadShared::default()));
        let alive = Arc::new(AtomicBool::new(true));
        let handle_num = handle as usize;
        {
            let mut handles = active_handles();
            if playstation::is_releasing() {
                drop(handles);
                unsafe { CloseHandle(handle) };
                return;
            }
            if let Some(m) = mac
                && handles.iter().any(|h| h.mac == Some(m))
            {
                drop(handles);
                tracing::info!(
                    path,
                    ?kind,
                    bt,
                    "Sony pad already open over its other transport (MAC match); skipping twin"
                );
                twins().push((path.to_string(), m));
                unsafe { CloseHandle(handle) };
                return;
            }
            handles.push(ActiveHandle {
                id,
                handle: handle_num,
                path: path.to_string(),
                mac,
                slot: None,
                shared: Arc::clone(&shared),
                alive: Arc::clone(&alive),
                releasing: false,
            });
        }

        {
            static SAID: Mutex<Vec<String>> = Mutex::new(Vec::new());
            let mut said = SAID.lock().unwrap_or_else(PoisonError::into_inner);
            if !said.contains(&path.to_string()) {
                said.push(path.to_string());
                tracing::info!(path, ?kind, bt, dongle, "Sony pad connected on raw HID");
            }
        }
        playstation::on_pad_connected();

        let spawned = std::thread::Builder::new().name("hid-pad".into()).spawn(move || {
            run_reader(
                handle_num as HANDLE,
                id,
                kind,
                sony,
                bt,
                dongle,
                input_len,
                feature_len,
                output_len,
                shared,
                alive,
            );
        });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, path, "no reader thread for a Sony pad");
            unregister_pad(id);
            unsafe { CloseHandle(handle) };
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run_reader(
        handle: HANDLE,
        id: u64,
        kind: Kind,
        sony: playstation::Sony,
        bt: bool,
        dongle: bool,
        input_len: usize,
        feature_len: usize,
        output_len: usize,
        shared: Arc<Mutex<PadShared>>,
        alive: Arc<AtomicBool>,
    ) {
        // SAFETY: unnamed manual-reset Win32 events.
        let (read_event, write_event) = unsafe {
            (
                CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()),
                CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()),
            )
        };
        let mut buf = vec![0u8; input_len.max(128)];
        let touchpad_mode = touchpad::mode();
        let mut tracker = touchpad::TouchpadTracker::new();
        let mut seq = 0u8;
        let mut sent_rumble = (0u16, 0u16);
        // Initialize sent_triggers as dirty (`0xFF`) so the first report always
        // clears stale trigger resistance left behind by a prior game/crash (#1285).
        let mut sent_triggers = playstation::Triggers {
            left: [0xFF; 11],
            right: [0xFF; 11],
        };
        let mut sent_lightbar: Option<[u8; 3]> = None;
        let mut sent_leds: Option<u8> = None;
        let mut write_failed = false;

        // Unconditionally clear stale DualSense adaptive triggers (`0x05`) on open,
        // even when `triggers_enabled()` is false (#1285).
        if sony == playstation::Sony::DualSense && output_len > 0 {
            let clear = playstation::release_report_with_seq(sony, bt, output_len, false, false, seq);
            seq = (seq + 1) & 0x0F;
            let _ = write_report(handle, write_event, &clear);
        }

        'pad: while alive.load(Ordering::Relaxed) && !playstation::is_releasing() {
            if read_event.is_null() {
                break 'pad;
            }
            let (wanted_rumble, slot) = {
                let s = shared.lock().unwrap_or_else(PoisonError::into_inner);
                (s.rumble.speeds(), s.slot)
            };
            let wanted_triggers = playstation::triggers();
            let wanted_lightbar = playstation::lightbar();
            let wanted_leds = playstation::player_leds_for_slot(slot);
            let need_lightbar = wanted_lightbar.is_some() && wanted_lightbar != sent_lightbar;
            let need_leds = wanted_leds != sent_leds;
            if (wanted_rumble != sent_rumble
                || wanted_triggers != sent_triggers
                || need_lightbar
                || need_leds)
                && output_len > 0
            {
                let outgoing_triggers =
                    playstation::resolve_trigger_transition(sent_triggers, wanted_triggers);
                let outgoing_leds = match (sent_leds, wanted_leds) {
                    (_, Some(leds)) => Some(leds),
                    (Some(_), None) => Some(playstation::PLAYER_LED_IMMEDIATE),
                    (None, None) => None,
                };
                sent_rumble = wanted_rumble;
                sent_triggers = wanted_triggers;
                sent_lightbar = wanted_lightbar;
                sent_leds = wanted_leds;
                let report = playstation::output_report(
                    sony,
                    bt,
                    output_len,
                    wanted_rumble.0,
                    wanted_rumble.1,
                    outgoing_triggers,
                    wanted_lightbar,
                    outgoing_leds,
                    seq,
                );
                seq = (seq + 1) & 0x0F;
                if !write_report(handle, write_event, &report)
                    && !write_failed
                    && !playstation::is_releasing()
                {
                    write_failed = true;
                    tracing::debug!(?kind, bt, "a Sony pad output report did not go out");
                }
            }
            if !alive.load(Ordering::Relaxed) || playstation::is_releasing() {
                break 'pad;
            }

            // SAFETY: zeroed OVERLAPPED with our manual-reset event.
            let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
            overlapped.hEvent = read_event;
            let mut got = 0u32;
            // SAFETY: `buf` and `overlapped` stay alive until the read completes or is cancelled.
            let started = unsafe {
                ReadFile(
                    handle,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    std::ptr::null_mut(),
                    &mut overlapped,
                )
            };
            // SAFETY: plain query.
            if started == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
                break 'pad;
            }
            loop {
                // SAFETY: overlapped read started above.
                let done =
                    unsafe { GetOverlappedResultEx(handle, &overlapped, &mut got, QUIET_MS, 0) };
                if done != 0 {
                    if got == 0 {
                        break 'pad;
                    }
                    break;
                }
                // SAFETY: plain query.
                if unsafe { GetLastError() } != WAIT_TIMEOUT {
                    break 'pad;
                }
                if !alive.load(Ordering::Relaxed) || playstation::is_releasing() {
                    // SAFETY: cancel and drain before leaving loop.
                    unsafe {
                        CancelIoEx(handle, &overlapped);
                        GetOverlappedResult(handle, &overlapped, &mut got, 1);
                    }
                    break 'pad;
                }
                tracker.reset();
                shared
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .touch_pulse = None;
                if (bt || dongle) && !request_full_reports(handle, kind, feature_len) {
                    // SAFETY: cancel and drain before leaving loop.
                    unsafe {
                        CancelIoEx(handle, &overlapped);
                        GetOverlappedResult(handle, &overlapped, &mut got, 1);
                    }
                    break 'pad;
                }
            }

            let report = &buf[..got as usize];
            if dongle && dongle_empty(report) {
                tracker.reset();
                let mut s = shared.lock().unwrap_or_else(PoisonError::into_inner);
                s.state = None;
                s.touch_pulse = None;
            } else if let Some(mut parsed) = parse(kind, bt, report) {
                let now = Instant::now();
                let mut pulse_update: Option<Option<(u32, Instant)>> = None;
                if touchpad_mode != touchpad::TouchpadMode::Off {
                    let packets = touchpad::parse_report(sony, report, bt);
                    let (create_held, click_held) = playstation::raw_clicks(sony, report, bt);
                    let out = tracker.update(
                        touchpad_mode,
                        &packets,
                        click_held,
                        crate::mapmouse::is_map_active(),
                        false,
                        now,
                    );
                    if out.click_as_menu {
                        playstation::apply_split_click(&mut parsed, create_held);
                    }
                    if out.map_pan != [0.0, 0.0] {
                        crate::mapmouse::on_touchpad_drag(out.map_pan[0], out.map_pan[1]);
                    }
                    if out.map_zoom != 0 {
                        crate::mapmouse::on_touchpad_zoom(out.map_zoom);
                    }
                    if out.clear_pulse {
                        pulse_update = Some(None);
                    }
                    if out.pulse_buttons != 0 {
                        pulse_update = Some(Some((
                            out.pulse_buttons,
                            now + touchpad::PULSE_DURATION,
                        )));
                    }
                }
                let mut s = shared.lock().unwrap_or_else(PoisonError::into_inner);
                s.state = Some((parsed, now));
                if let Some(pulse) = pulse_update {
                    s.touch_pulse = pulse;
                }
            }
        }

        // Mark releasing before writing the final release report so retry cancels
        // from `stop_all()` cannot abort our trigger-off / motor-stop packet.
        if let Some(entry) = active_handles().iter_mut().find(|e| e.id == id) {
            entry.releasing = true;
        }
        // Unconditionally release DualSense adaptive triggers (`0x05`) on exit /
        // disconnect even when `triggers_enabled()` is false (#1285).
        let should_release = sony == playstation::Sony::DualSense
            || sent_rumble != (0, 0)
            || sent_lightbar.is_some()
            || sent_leds.is_some();
        if should_release && output_len > 0 {
            let release = playstation::release_report_with_seq(
                sony,
                bt,
                output_len,
                sent_lightbar.is_some(),
                sent_leds.is_some(),
                seq,
            );
            let _ = write_report(handle, write_event, &release);
        }

        alive.store(false, Ordering::Relaxed);
        unregister_pad(id);
        // SAFETY: ours, removed from `ACTIVE_HANDLES`, no further readers or writers.
        unsafe {
            for ev in [read_event, write_event] {
                if !ev.is_null() {
                    CloseHandle(ev);
                }
            }
            CloseHandle(handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hid_pads_keep_their_host_slots_when_the_device_list_changes() {
        let mut owners = vec![None, None];
        // XInput owns slot 0. Both Sony devices must still be found.
        assert_eq!(claim_slot(owners.iter_mut(), 1), Some(0));
        assert_eq!(claim_slot(owners.iter_mut(), 2), Some(1));
        assert_eq!(claim_slot(owners.iter_mut(), 3), None);
        // XInput takes slot 1. Slot 2 still belongs to the second pad, even
        // though the first pad is free. Reassign the displaced pad to slot 3.
        owners[0] = None;
        assert_eq!(claim_slot(owners.iter_mut(), 2), Some(1));
        assert_eq!(claim_slot(owners.iter_mut(), 3), Some(0));
        // Unplug the first device and plug in a new one. The survivor keeps
        // its slot even though its index in the HID device list changed.
        owners.remove(0);
        owners.push(None);
        assert_eq!(claim_slot(owners.iter_mut(), 3), Some(1));
        assert_eq!(owners, [Some(2), Some(3)]);
    }

    /// The CRC-32 of the standard check string.
    #[test]
    fn crc32_matches_the_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    /// A Bluetooth report's CRC: the seed byte goes before the report's own
    /// bytes, and the result lies little-endian in the last four.
    fn sign_input(data: &mut [u8]) {
        let crc = signed_crc(0xA1, &data[..data.len() - 4]).to_le_bytes();
        let n = data.len();
        data[n - 4..].copy_from_slice(&crc);
    }

    fn ds4_usb() -> Vec<u8> {
        let mut d = vec![0u8; 64];
        d[0] = 0x01;
        d[1..5].fill(128); // centred sticks
        d[5] = 0x08; // hat neutral
        d
    }

    fn dualsense_usb() -> Vec<u8> {
        let mut d = vec![0u8; 64];
        d[0] = 0x01;
        d[1..5].fill(128);
        d[8] = 0x08; // hat neutral
        d
    }

    #[test]
    fn a_neutral_report_is_a_centred_pad() {
        for kind in [Kind::Ds4, Kind::DualSense] {
            let d = if kind == Kind::Ds4 {
                ds4_usb()
            } else {
                dualsense_usb()
            };
            assert_eq!(parse(kind, false, &d), Some(PadState::default()));
        }
    }

    #[test]
    fn buttons_map_to_the_console_bits() {
        // DualSense USB: buttons0 at 8, buttons1 at 9.
        let mut d = dualsense_usb();
        d[8] = 0x20 | 0x08; // cross, hat neutral
        d[9] = 0x20; // options
        let p = parse(Kind::DualSense, false, &d).unwrap();
        assert_eq!(p.buttons, A | MENU);
        // DualShock USB: buttons0 at 5, buttons1 at 6.
        let mut d = ds4_usb();
        d[5] = 0x10 | 0x80 | 0x08; // square, triangle, hat neutral
        d[6] = 0x01 | 0x40; // L1, L3
        let p = parse(Kind::Ds4, false, &d).unwrap();
        assert_eq!(p.buttons, X | Y | LEFT_SHOULDER | LEFT_STICK);
    }

    #[test]
    fn the_touchpad_click_reads_as_view() {
        let mut d = dualsense_usb();
        d[10] = 0x02; // buttons2: touchpad
        assert_eq!(parse(Kind::DualSense, false, &d).unwrap().buttons, VIEW);
        let mut d = ds4_usb();
        d[7] = 0x02;
        assert_eq!(parse(Kind::Ds4, false, &d).unwrap().buttons, VIEW);
        // The PS home button stays dropped.
        let mut d = dualsense_usb();
        d[10] = 0x01;
        assert_eq!(parse(Kind::DualSense, false, &d).unwrap().buttons, 0);
    }

    #[test]
    fn the_hat_covers_eight_directions_and_neutral() {
        let mut d = dualsense_usb();
        for (value, bits) in [
            (0u8, UP),
            (2, RIGHT),
            (4, DOWN),
            (6, LEFT),
            (1, UP | RIGHT),
            (8, 0),
            (15, 0),
        ] {
            d[8] = value;
            assert_eq!(
                parse(Kind::DualSense, false, &d).unwrap().buttons,
                bits,
                "hat {value}"
            );
        }
    }

    #[test]
    fn sticks_and_triggers_span_their_ranges() {
        let mut d = dualsense_usb();
        d[1] = 0; // left x: full left
        d[2] = 255; // left y: full down
        d[3] = 255; // right x: full right
        d[5] = 255; // left trigger
        d[6] = 128; // right trigger: half
        let p = parse(Kind::DualSense, false, &d).unwrap();
        assert_eq!(p.left_x, -1.0);
        assert_eq!(p.left_y, -1.0); // down is negative
        assert_eq!(p.right_x, 1.0);
        assert_eq!(p.left_trigger, 1.0);
        assert!((p.right_trigger - 128.0 / 255.0).abs() < 1e-6);
        // DualShock: triggers after the buttons.
        let mut d = ds4_usb();
        d[8] = 255;
        d[9] = 255;
        let p = parse(Kind::Ds4, false, &d).unwrap();
        assert_eq!((p.left_trigger, p.right_trigger), (1.0, 1.0));
    }

    #[test]
    fn bluetooth_reports_parse_with_their_offsets_and_crc() {
        // DualShock 0x11: common at 3, buttons0 at 7, triggers at 10.
        let mut d = vec![0u8; 78];
        d[0] = 0x11;
        d[3..7].fill(128);
        d[7] = 0x40 | 0x08; // circle, hat neutral
        d[10] = 255;
        sign_input(&mut d);
        let p = parse(Kind::Ds4, true, &d).unwrap();
        assert_eq!(p.buttons, B);
        assert_eq!(p.left_trigger, 1.0);
        // A flipped byte fails the CRC.
        d[7] ^= 0x01;
        assert_eq!(parse(Kind::Ds4, true, &d), None);
        // DualSense 0x31: common at 2, buttons0 at 9.
        let mut d = vec![0u8; 78];
        d[0] = 0x31;
        d[2..6].fill(128);
        d[9] = 0x20 | 0x08; // cross, hat neutral
        sign_input(&mut d);
        assert_eq!(parse(Kind::DualSense, true, &d).unwrap().buttons, A);
    }

    #[test]
    fn padded_dualsense_bluetooth_simple_report_uses_its_own_layout() {
        let mut d = [0u8; 78];
        d[..10].copy_from_slice(&[0x01, 125, 124, 125, 129, 8, 0, 40, 0, 0]);
        let neutral = parse(Kind::DualSense, true, &d).unwrap();
        assert_eq!(neutral.buttons, 0);
        assert_eq!((neutral.left_trigger, neutral.right_trigger), (0.0, 0.0));
        d[5] = 0x28; // Cross with a neutral hat.
        d[8] = 255; // Full left trigger.
        for report in [&d[..10], &d[..]] {
            let active = parse(Kind::DualSense, true, report).unwrap();
            assert_eq!(active.buttons, A);
            assert_eq!((active.left_trigger, active.right_trigger), (1.0, 0.0));
        }
    }

    #[test]
    fn distinguishes_bluetooth_hid_service_paths_from_usb_paths() {
        assert!(bluetooth_path(
            r"\\?\hid#{00001124-0000-1000-8000-00805F9B34FB}_vid&0002054c_pid&0ce6#example"
        ));
        assert!(bluetooth_path(r"\\?\BTHENUM#example"));
        assert!(!bluetooth_path(r"\\?\hid#vid_054c&pid_0ce6#example"));
    }

    #[test]
    fn the_minimal_ds4_bluetooth_report_has_no_triggers() {
        let mut d = vec![0u8; 10];
        d[0] = 0x01;
        d[1..5].fill(128);
        d[5] = 0x20 | 0x08; // cross, hat neutral
        let p = parse(Kind::Ds4, true, &d).unwrap();
        assert_eq!(p.buttons, A);
        assert_eq!((p.left_trigger, p.right_trigger), (0.0, 0.0));
        assert_eq!(parse(Kind::Ds4, false, &d), Some(p)); // Short reports remain unambiguous.
        d.resize(78, 0);
        d[8] = 255; // Padding or unused bytes cannot become USB trigger values.
        assert_eq!(parse(Kind::Ds4, true, &d), Some(p));
    }

    #[test]
    fn rumble_reports_carry_the_motors_and_a_valid_crc() {
        // DualShock USB: id 0x05, motors at 4 and 5.
        let d = rumble(Kind::Ds4, false, 0x12, 0x34, 0);
        assert_eq!((d[0], d[1], d[4], d[5]), (0x05, 0x01, 0x34, 0x12));
        // DualShock Bluetooth: id 0x11, hw control, motors at 6 and 7, CRC.
        let d = rumble(Kind::Ds4, true, 0x12, 0x34, 0);
        assert_eq!(
            (d[0], d[1], d[3], d[6], d[7]),
            (0x11, 0xC4, 0x01, 0x34, 0x12)
        );
        assert_eq!(
            u32::from_le_bytes(d[74..78].try_into().unwrap()),
            signed_crc(0xA2, &d[..74])
        );
        // DualSense USB: id 0x02, haptics flags, motors at 3 and 4.
        let d = rumble(Kind::DualSense, false, 0x12, 0x34, 0);
        assert_eq!((d[0], d[1], d[3], d[4]), (0x02, 0x03, 0x34, 0x12));
        // DualSense Bluetooth: id 0x31, tag, sequence, motors at 5 and 6.
        let d = rumble(Kind::DualSense, true, 0x12, 0x34, 5);
        assert_eq!(
            (d[0], d[1], d[2], d[3], d[5], d[6]),
            (0x31, 0x50, 0x10, 0x03, 0x34, 0x12)
        );
        assert_eq!(
            u32::from_le_bytes(d[74..78].try_into().unwrap()),
            signed_crc(0xA2, &d[..74])
        );
    }

    #[test]
    fn only_sony_pads_we_know_are_taken() {
        assert_eq!(kind(0x054c, 0x05c4), Some(Kind::Ds4));
        assert_eq!(kind(0x054c, 0x09cc), Some(Kind::Ds4));
        assert_eq!(kind(0x054c, 0x0ba0), Some(Kind::Ds4)); // DS4 wireless USB adapter
        assert_eq!(kind(0x054c, 0x0ce6), Some(Kind::DualSense));
        assert_eq!(kind(0x054c, 0x0df2), Some(Kind::DualSense));
        assert_eq!(kind(0x045e, 0x028e), None); // an Xbox pad
    }

    #[test]
    fn mac_and_dongle_empty_helpers_validate_bytes() {
        assert_eq!(
            mac_from_pairing(&[0x09, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0x00]),
            Some([0x66, 0x55, 0x44, 0x33, 0x22, 0x11])
        );
        assert_eq!(mac_from_pairing(&[0x09, 0, 0, 0, 0, 0, 0]), None);
        assert_eq!(mac_from_pairing(&[0x09, 1, 2, 3]), None);
        assert_eq!(
            serial_mac("11:22:33:44:55:66"),
            Some([0x66, 0x55, 0x44, 0x33, 0x22, 0x11])
        );
        assert_eq!(
            serial_mac("112233445566"),
            Some([0x66, 0x55, 0x44, 0x33, 0x22, 0x11])
        );
        assert_eq!(serial_mac("00:00:00:00:00:00"), None);
        assert_eq!(serial_mac("not-a-mac"), None);

        let mut report = [0u8; 64];
        report[0] = 0x01;
        assert!(!dongle_empty(&report));
        report[31] = 0x04;
        assert!(dongle_empty(&report));
        assert!(!dongle_empty(&report[..32]));
    }

    #[test]
    fn foreign_reports_are_refused() {
        assert_eq!(parse(Kind::Ds4, true, &[]), None);
        assert_eq!(parse(Kind::Ds4, true, &[0x02; 64]), None);
        assert_eq!(parse(Kind::DualSense, true, &[0x31; 78]), None); // CRC all zeros
    }

    /// The path Windows 11 gives a DualShock 4 paired over Bluetooth has the
    /// Bluetooth HID service's GUID and no `BTHENUM`; a USB path has neither,
    /// and tells by the length of its input reports.
    #[cfg(windows)]
    #[test]
    fn a_paired_pad_is_known_as_bluetooth() {
        let paired =
            r"\\?\hid#{00001124-0000-1000-8000-00805f9b34fb}_vid&0002054c_pid&09cc#example";
        assert!(devices::bluetooth(paired, 547));
        assert!(devices::bluetooth(paired, 0));
        assert!(devices::bluetooth(r"\\?\hid#bthenum#x", 0));
        let usb = r"\\?\hid#vid_054c&pid_09cc&mi_03#example";
        assert!(!devices::bluetooth(usb, 64));
        assert!(!devices::bluetooth(usb, 0));
        assert!(devices::bluetooth(usb, 547));
    }

    #[cfg(windows)]
    #[test]
    fn output_reports_are_padded_to_what_windows_wants() {
        let report = rumble(Kind::Ds4, true, 1, 2, 0);
        let n = report.len();
        let padded = devices::padded(report.clone(), 547);
        assert_eq!(padded.len(), 547);
        assert_eq!(&padded[..n], &report[..]);
        assert!(padded[n..].iter().all(|&b| b == 0));
        assert_eq!(devices::padded(report.clone(), 0), report);
    }

    /// Needs a Sony pad connected: prints what it reads of it for ten seconds.
    /// `cargo test -p victory-hle --lib connected_sony_pads -- --ignored --nocapture`
    #[cfg(windows)]
    #[test]
    #[ignore = "needs a pad"]
    fn connected_sony_pads() {
        let mut pads = devices::Pads;
        let mut seen = 0;
        for _ in 0..100 {
            if let Some(state) = pads.pad(0) {
                seen += 1;
                if seen % 10 == 1 {
                    println!(
                        "pad 0: buttons {:#06x} lt {:.2} rt {:.2} left ({:.2}, {:.2}) right ({:.2}, {:.2})",
                        state.buttons,
                        state.left_trigger,
                        state.right_trigger,
                        state.left_x,
                        state.left_y,
                        state.right_x,
                        state.right_y
                    );
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(seen > 0, "no reading from a Sony pad in ten seconds");
    }
}
