//! Keeps the title running past the instructions of its console build that this PC's processor
//! cannot execute. Each of them stops the title with STATUS_ILLEGAL_INSTRUCTION; the vectored
//! handler passes that fault to [`emulate`], which does the instruction's work on the saved
//! context and resumes after it, and, where it can, rewrites the busiest ones in place (CLWB,
//! MONITORX and MWAITX, the `clzero` zeroing loops, which run from a title's first frames) so
//! that they stop faulting.
//!
//! The decoder (`console_insn_decode.rs`) and [`emulate`] are written for this project from AMD's
//! and Intel's manuals and Microsoft's documented CONTEXT layout.

#[path = "console_insn_decode.rs"]
mod decode;

use decode::{Field, FieldOp, Found, Insn};
use std::cell::Cell;
use std::sync::atomic::{
    AtomicU64, AtomicUsize,
    Ordering::{Acquire, Relaxed, Release},
};
use windows_sys::Win32::System::Diagnostics::Debug::CONTEXT;

const CONTINUE_EXECUTION: i32 = -1;

/// Whether what Windows said about memory is remembered per thread (the regions it found
/// writable, the code bytes it found readable) and not asked again at every emulated
/// instruction. A query walks the pages of the region it answers for: asked from outside, it
/// took 2-9 ms in the title's heaps of 0.6-2.2 GB and 89 ms in its 6.2 GB page pool (run 30),
/// and the title zeroes blocks of them with `clzero` loops all through a frame: six of its
/// threads spent 25-78 % of their time inside that query (runs 29 and 30), about 27 s of
/// processor time in Windows per 9 s frame. On by default; `VICTORY_CLZERO_ASK=1` asks every
/// time, as before.
fn remembers() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CLZERO_ASK").is_none_or(|v| v != "1"))
}

/// Answers a remembered region gives before Windows is asked about it again: one freed or
/// protected meanwhile is forgotten then.
const ANSWERS: u32 = 4096;

thread_local! {
    /// The regions Windows last said are committed and writable (start, end), newest first,
    /// and the answers they gave since they were emptied.
    static WRITABLE: Cell<([(usize, usize); 4], u32)> = const { Cell::new(([(0, 0); 4], 0)) };
    /// Faulting addresses and the code bytes found readable there, newest first.
    static CODE: Cell<[(usize, usize); 8]> = const { Cell::new([(0, 0); 8]) };
}

/// Instructions emulated, the times Windows was asked about memory for them, and the bytes
/// `clzero` loops zeroed, since the start.
static EMULATED: AtomicU64 = AtomicU64::new(0);
static ASKED: AtomicU64 = AtomicU64::new(0);
static ZEROED: AtomicU64 = AtomicU64::new(0);

/// Whether `monitorx` and `mwaitx` are replaced in the title's code the first time they fault
/// (`monitorx` by a 3-byte no-op, `mwaitx` by `pause` and a no-op), so that they never fault
/// again. Emulated, each pass of such a wait loop is two trips into Windows and back, through
/// every vectored handler, and no lighter a wait for it: the emulation does no more than
/// `pause` either, and the loop looks at its value again after it. On by default;
/// `VICTORY_PATCH_WAITS=0` emulates each time, as before.
fn patches_waits() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PATCH_WAITS").is_none_or(|v| v != "0"))
}

/// What replaces the 3 bytes of a wait instruction.
fn wait_patch(what: Insn) -> Option<[u8; 3]> {
    match what {
        Insn::Monitorx => Some([0x0f, 0x1f, 0x00]),
        Insn::Mwaitx => Some([0xf3, 0x90, 0x90]),
        _ => None,
    }
}

/// Whether a `clwb` is replaced in the title's code the first time it faults, place by place,
/// by a no-op of its own length ([`clwb_nop`]), so that it never faults there again: the PC's
/// memory is coherent, and the write-back has nothing to do here but cost an exception at each
/// pass. On by default; `VICTORY_PATCH_CLWB=0` steps over each time, as before.
fn patches_clwb() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PATCH_CLWB").is_none_or(|v| v != "0"))
}

/// The no-op that replaces the CLWB `code` (the whole instruction, as decoded): the multi-byte
/// `nop` (`0F 1F /0`) with the same prefixes and the same memory operand bytes, so exactly as
/// long; a `nop` names memory without touching it. `None` with a LOCK prefix (F0) in front,
/// which would make the `nop` an illegal instruction in its turn.
fn clwb_nop(code: &[u8]) -> Option<Vec<u8>> {
    // No prefix byte is 0F: the first one is the opcode's.
    let at = code.iter().position(|&b| b == 0x0f)?;
    if code[..at].contains(&0xf0) || code.get(at + 1) != Some(&0xae) {
        return None;
    }
    let modrm = *code.get(at + 2)?;
    let mut nop = code.to_vec();
    nop[at + 1] = 0x1f;
    // ModRM's reg field: CLWB's /6 becomes the no-op's /0; mode, r/m, SIB and displacement stay.
    nop[at + 2] = modrm & !0x38;
    Some(nop)
}

/// Whether a `clzero` loop ([`Insn::ClzeroLoop`]) is replaced the first time it faults
/// by a jump to the same loop with plain stores ([`clzero_stub`]). In one run: 25,000
/// exceptions a second, 2,100 a frame, at five such loops of one function of the title, for
/// some kilobytes each; ten times what the wait instructions raised. On by default;
/// `VICTORY_PATCH_CLZERO=0` emulates each time, as before.
fn patches_clzero() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PATCH_CLZERO").is_none_or(|v| v != "0"))
}

/// `jmp rel32` at `at` to `to`, if it reaches.
pub(crate) fn jump(at: usize, to: usize) -> Option<[u8; 5]> {
    let rel = i32::try_from(to as i64 - (at as i64 + 5)).ok()?;
    let [a, b, c, d] = rel.to_le_bytes();
    Some([0xe9, a, b, c, d])
}

/// The `clzero` loop of 12 bytes at `at` with plain stores, as code at `stub`: every register
/// and the flags come out as the loop leaves them. `cmp` is its `cmp rax, reg` (3 bytes, the
/// register not `rax`), `None` for another form. (The scratch register is saved on the stack
/// and back before the compare, whose register it may be.)
fn clzero_stub(at: usize, stub: usize, cmp: [u8; 3]) -> Option<Vec<u8>> {
    if !matches!(cmp[0], 0x48 | 0x4c) || cmp[1] != 0x39 || cmp[2] & 0xc7 != 0xc0 || (cmp[0] == 0x48 && cmp[2] == 0xc0) {
        return None;
    }
    let mut code = vec![
        0x51, // push rcx
        0x48, 0x89, 0xc1, // mov rcx, rax
        0x48, 0x83, 0xe1, 0xc0, // and rcx, -64
    ];
    for k in 0..8 {
        code.extend([0x48, 0xc7, 0x41, k * 8, 0, 0, 0, 0]); // mov qword [rcx + 8k], 0
    }
    code.push(0x59); // pop rcx
    code.extend([0x48, 0x83, 0xc0, 0x40]); // add rax, 0x40
    code.extend(cmp);
    let back = -(code.len() as i64 + 2);
    code.extend([0x72, i8::try_from(back).ok()? as u8]); // jb the start
    let end = stub + code.len();
    code.extend(jump(end, at + 12)?);
    Some(code)
}

/// Room for [`clzero_stub`]s near the title's code: where it is and the bytes used.
static STUBS: std::sync::Mutex<Option<(usize, usize)>> = std::sync::Mutex::new(None);
pub(crate) const STUBS_LEN: usize = 64 << 10;

/// Memory for code within reach of a `jmp rel32` at `at`.
pub(crate) fn near(at: usize) -> Option<usize> {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc};
    let at = at & !0xffff;
    (0x10_0000..0x7000_0000).step_by(0x10_0000).flat_map(|d| [at.checked_sub(d), at.checked_add(d)]).flatten().find_map(|place| {
        // SAFETY: reserves free memory at that address or fails.
        let got = unsafe { VirtualAlloc(place as *const _, STUBS_LEN, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) } as usize;
        (got != 0).then_some(got)
    })
}

/// Replaces the `clzero` loop at `at`, whose 12 bytes are `code`: whether it did.
///
/// No thread is ever inside the loop's other instructions (the emulation does the whole loop
/// in one), so the five bytes of the jump may take the place of two of them.
///
/// # Safety
/// `at` is in the title's code, which stays mapped.
unsafe fn patch_clzero(at: usize, code: &[u8]) -> bool {
    let &[a, b, c, d, e, _, _, x, y, z, 0x72, 0xf4] = code else {
        return false;
    };
    let mut stubs = STUBS.lock().unwrap_or_else(|e| e.into_inner());
    if stubs.is_none() {
        *stubs = near(at).map(|place| (place, 0));
    }
    let Some((place, used)) = stubs.as_mut() else {
        return false;
    };
    let stub = *place + *used;
    let (Some(body), Some(jump)) = (clzero_stub(at, stub, [x, y, z]), jump(at, stub)) else {
        return false;
    };
    if *used + body.len() > STUBS_LEN || (at & 15) + 5 > 16 {
        return false;
    }
    // SAFETY: inside the memory made for it, which nothing runs yet; then the title's code.
    unsafe {
        std::ptr::copy_nonoverlapping(body.as_ptr(), stub as *mut u8, body.len());
        *used += body.len().next_multiple_of(16);
        patch(at, [a, b, c, d, e], jump)
    }
}

/// The aligned 16 bytes `word` around address `at` with the bytes at `at` replaced; `None`
/// where they do not all lie in those 16. (16 and not 8: the title's busiest one lies over the
/// end of its 8 and took 28,000 exceptions a second, run cpu-6.)
fn with_patch(word: u128, at: usize, patch: &[u8]) -> Option<u128> {
    let offset = at & 15;
    if offset + patch.len() > 16 {
        return None;
    }
    let mut bytes = word.to_le_bytes();
    bytes[offset..offset + patch.len()].copy_from_slice(patch);
    Some(u128::from_le_bytes(bytes))
}

/// One thread at a time changes code: a second one would take the first one's loosened
/// protection for the page's own. [`REPLACED`] is written under it too.
static PATCHING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A place this module has rewritten in the title's code, or is rewriting, and the bytes it
/// writes there (little-endian in two words, and how many). `at` is 0 in a free slot, and is set
/// after the bytes, so that whoever finds the place finds its bytes.
struct Replaced {
    at: AtomicUsize,
    low: AtomicU64,
    high: AtomicU64,
    len: AtomicUsize,
}

/// Room for the places rewritten. When it is full no further place is rewritten: each is then
/// emulated at every fault, as without rewriting, so that every rewritten place is known.
const REPLACED_ROOM: usize = 256;

/// The places rewritten ([`Replaced`]): a thread whose fault at one of them is handled only
/// after another thread rewrote it finds new bytes there, not the instruction it faulted on, and
/// is sent back to run them ([`replaced_meanwhile`]).
static REPLACED: [Replaced; REPLACED_ROOM] = [const {
    Replaced { at: AtomicUsize::new(0), low: AtomicU64::new(0), high: AtomicU64::new(0), len: AtomicUsize::new(0) }
}; REPLACED_ROOM];

/// How many of [`REPLACED`]'s slots have been taken at some time: the ones looked through.
static REPLACED_USED: AtomicUsize = AtomicUsize::new(0);

/// The bytes this module writes, or wrote, at `at`, as 16 bytes and how many of them count.
fn replacement_at(at: usize) -> Option<([u8; 16], usize)> {
    let used = REPLACED_USED.load(Acquire);
    REPLACED[..used].iter().find(|s| s.at.load(Acquire) == at).map(|s| {
        let word = u128::from(s.low.load(Acquire)) | (u128::from(s.high.load(Acquire)) << 64);
        (word.to_le_bytes(), s.len.load(Acquire))
    })
}

/// What [`note_replacement`] changed, for [`take_back`]: the slot, and what it held before
/// (`None`: it was free).
struct Noted {
    slot: usize,
    before: Option<(u64, u64, usize)>,
}

/// Notes, before they are stored, that the bytes `new` (at most 16) are going to be written at
/// `at`; `None` when there is no room left. Under [`PATCHING`] only.
fn note_replacement(at: usize, new: &[u8]) -> Option<Noted> {
    let mut bytes = [0u8; 16];
    bytes[..new.len()].copy_from_slice(new);
    let word = u128::from_le_bytes(bytes);
    let used = REPLACED_USED.load(Relaxed);
    let (slot, before) = match REPLACED[..used].iter().position(|s| s.at.load(Relaxed) == at) {
        Some(i) => {
            let s = &REPLACED[i];
            (i, Some((s.low.load(Relaxed), s.high.load(Relaxed), s.len.load(Relaxed))))
        }
        None => {
            let free = REPLACED[..used].iter().position(|s| s.at.load(Relaxed) == 0);
            (free.or_else(|| (used < REPLACED_ROOM).then_some(used))?, None)
        }
    };
    let s = &REPLACED[slot];
    s.low.store(word as u64, Release);
    s.high.store((word >> 64) as u64, Release);
    s.len.store(new.len(), Release);
    s.at.store(at, Release);
    if slot == used {
        REPLACED_USED.store(used + 1, Release);
    }
    Some(Noted { slot, before })
}

/// Takes back a [`note_replacement`] whose bytes were not stored after all: the slot is free
/// again, or holds what it held before. Under [`PATCHING`] only.
fn take_back(noted: Noted) {
    let s = &REPLACED[noted.slot];
    match noted.before {
        Some((low, high, len)) => {
            s.low.store(low, Release);
            s.high.store(high, Release);
            s.len.store(len, Release);
        }
        None => s.at.store(0, Release),
    }
}

/// Whether the fault at `rip` (`n` bytes readable there) was taken on bytes that another thread
/// has replaced since: the place is noted ([`note_replacement`], which comes before the store),
/// and either what is there no longer decodes (`unknown`) or it is by now the very bytes noted.
/// Those do not fault, so the thread can resume at `rip` and run them. A noted place whose bytes
/// still decode and are not the noted ones (the store is still to come, or did not happen) is
/// emulated as usual.
fn replaced_meanwhile(rip: usize, n: usize, unknown: bool) -> bool {
    // The decoder's reads of the code come before the reads here.
    std::sync::atomic::fence(Acquire);
    let Some((bytes, len)) = replacement_at(rip) else {
        return false;
    };
    // SAFETY: the `len` bytes read lie inside the `n` readable ones at `rip`.
    unknown || (len <= n && (0..len).all(|k| unsafe { std::ptr::read_volatile((rip + k) as *const u8) } == bytes[k]))
}

/// Replaces the bytes at `at`, which are `was`, by `patch`, in one store that other threads
/// see whole: whether they are replaced now (not where they cross 16 aligned bytes, or the page
/// cannot be written).
///
/// # Safety
/// `at` is in code that stays mapped, and `patch` does for it what `was` does.
unsafe fn patch<const N: usize>(at: usize, was: [u8; N], patch: [u8; N]) -> bool {
    // SAFETY: what the caller promises.
    unsafe { patch_bytes(at, &was, &patch) }
}

/// [`patch`] for a length known only when the code is looked at (a CLWB's); `false` where `was`
/// and `patch` are not as long as each other.
///
/// # Safety
/// As for [`patch`].
unsafe fn patch_bytes(at: usize, was: &[u8], patch: &[u8]) -> bool {
    use std::sync::atomic::Ordering::SeqCst;
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let n = was.len();
    if patch.len() != n || (at & 15) + n > 16 || !std::is_x86_feature_detected!("cmpxchg16b") {
        return false;
    }
    let _one = PATCHING.lock().unwrap_or_else(|e| e.into_inner());
    let word = (at & !15) as *mut u128;
    let here = (at & 15)..(at & 15) + n;
    let mut old = 0u32;
    // SAFETY: the aligned 16 bytes around the instruction lie in one page of mapped code, made
    // writable for the store and put back; the processor has the instruction (asked above).
    unsafe {
        if VirtualProtect(word.cast(), 16, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return false;
        }
        // What is there (zeros are replaced by zeros).
        let mut now = std::arch::x86_64::cmpxchg16b(word, 0, 0, SeqCst, SeqCst);
        let mut noted = None;
        let done = loop {
            let bytes = &now.to_le_bytes()[here.clone()];
            if bytes == patch {
                // (Another thread's fault at the same place: done already.)
                break true;
            }
            let Some(new) = (bytes == was).then(|| with_patch(now, at, patch)).flatten() else {
                break false;
            };
            // Noted before the store, so that a thread that already sees the new bytes finds the
            // place noted ([`replaced_meanwhile`]); taken back below if they are not stored. No
            // room to note it: the place is left as it is.
            if noted.is_none() {
                noted = note_replacement(at, patch);
                if noted.is_none() {
                    break false;
                }
            }
            let there = std::arch::x86_64::cmpxchg16b(word, now, new, SeqCst, SeqCst);
            if there == now {
                break true;
            }
            now = there;
        };
        if !done && let Some(noted) = noted {
            take_back(noted);
        }
        VirtualProtect(word.cast(), 16, old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), word.cast(), 16);
        done
    }
}

/// Diagnostics: how often each place in the title's code raises one of these exceptions, the
/// busiest logged every five seconds.
#[cfg(feature = "diagnostics")]
mod sites {
    use super::{AtomicU64, Relaxed};
    use std::sync::atomic::AtomicUsize;

    /// Address, what is there (an index into [`NAMES`]), exceptions since the last line.
    static SITES: [(AtomicUsize, AtomicUsize, AtomicU64); 512] =
        [const { (AtomicUsize::new(0), AtomicUsize::new(0), AtomicU64::new(0)) }; 512];
    const NAMES: [&str; 8] = ["other", "clwb", "monitorx", "mwaitx", "clzero", "clzero loop", "rdpru", "extrq/insertq"];
    static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    static PATCHED: AtomicU64 = AtomicU64::new(0);

    pub(super) fn patched() {
        PATCHED.fetch_add(1, Relaxed);
    }

    pub(super) fn count(at: usize, what: super::Insn) {
        use super::Insn as I;
        let kind = match what {
            I::Clwb => 1,
            I::Monitorx => 2,
            I::Mwaitx => 3,
            I::Clzero { .. } => 4,
            I::ClzeroLoop { .. } => 5,
            I::Rdpru => 6,
            I::Sse4a { .. } => 7,
            I::Rdpid { .. } | I::Ud2 => 0,
        };
        let mut i = (at ^ at >> 9) % SITES.len();
        for _ in 0..8 {
            let s = &SITES[i];
            let there = s.0.compare_exchange(0, at, Relaxed, Relaxed).unwrap_or_else(|there| there);
            if there == 0 || there == at {
                s.1.store(kind, Relaxed);
                s.2.fetch_add(1, Relaxed);
                break;
            }
            i = (i + 1) % SITES.len();
        }
        // Now and then: is a line due? Never waited for.
        if let Ok(mut last) = LAST.try_lock() {
            let since = *last.get_or_insert_with(std::time::Instant::now);
            if since.elapsed().as_secs() >= 5 {
                let s = since.elapsed().as_secs_f64();
                *last = Some(std::time::Instant::now());
                drop(last);
                line(s);
            }
        }
    }

    fn line(seconds: f64) {
        let mut all: Vec<(u64, usize, usize)> =
            SITES.iter().map(|s| (s.2.swap(0, Relaxed), s.0.load(Relaxed), s.1.load(Relaxed))).filter(|s| s.0 > 0).collect();
        all.sort_unstable_by_key(|s| std::cmp::Reverse(s.0));
        let mut kinds = [0u64; NAMES.len()];
        for s in &all {
            kinds[s.2] += s.0;
        }
        let kinds: Vec<String> = NAMES
            .iter()
            .zip(kinds)
            .filter(|(_, n)| *n > 0)
            .map(|(name, n)| format!("{name} {:.0}", n as f64 / seconds))
            .collect();
        let top: Vec<String> =
            all.iter().take(8).map(|s| format!("{:#x} {} {:.0}", s.1, NAMES[s.2], s.0 as f64 / seconds)).collect();
        tracing::info!(
            "console CPU instructions that fault, a second: {}; places replaced so far: {}; the busiest places: {}",
            kinds.join(", "),
            PATCHED.load(Relaxed),
            top.join(", ")
        );
    }
}

/// What Windows says about the memory at `va`; every question is counted in [`ASKED`].
fn query(va: usize) -> Option<windows_sys::Win32::System::Memory::MEMORY_BASIC_INFORMATION> {
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
    // SAFETY: plain data filled in by the query.
    let mut m: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let filled = unsafe { VirtualQuery(va as *const _, &mut m, size_of_val(&m)) };
    ASKED.fetch_add(1, Relaxed);
    (filled != 0).then_some(m)
}

/// Where the region `va` lies in ends, if it is committed and can be read; `None` if not.
fn readable_to(va: usize) -> Option<usize> {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, PAGE_GUARD, PAGE_NOACCESS};
    let m = query(va)?;
    let readable = m.State == MEM_COMMIT && m.Protect & (PAGE_NOACCESS | PAGE_GUARD) == 0;
    readable.then_some(m.BaseAddress as usize + m.RegionSize)
}

/// The most bytes one x86 instruction takes.
const MAX_INSN: usize = 15;

/// How many bytes of code at `rip` can be read, at most [`MAX_INSN`]: Windows is asked once for
/// the region `rip` lies in and, when that ends less than [`MAX_INSN`] bytes on, once more for
/// the region right after it, whose bytes count too if they can be read. `None` if the byte at
/// `rip` cannot be read.
fn code_len_at(rip: usize) -> Option<usize> {
    let end = readable_to(rip)?;
    let mut left = end.checked_sub(rip).filter(|&n| n > 0)?;
    if left < MAX_INSN
        && let Some(next) = readable_to(end)
    {
        left = left.max(next.saturating_sub(rip));
    }
    Some(left.min(MAX_INSN))
}

/// [`code_len_at`], remembered per thread for the place ([`remembers`]): Windows is not asked
/// again at every pass of a loop.
fn code_len(rip: usize) -> Option<usize> {
    let remember = remembers();
    if remember {
        let places = CODE.with(Cell::get);
        if let Some(&(_, n)) = places.iter().find(|&&(at, n)| at == rip && n > 0) {
            return Some(n);
        }
    }
    let n = code_len_at(rip)?;
    if remember {
        CODE.with(|c| {
            let mut places = c.get();
            places.rotate_right(1);
            places[0] = (rip, n);
            c.set(places);
        });
    }
    Some(n)
}

fn writable(va: usize, bytes: usize) -> bool {
    writable_to(va, va + bytes) == Some(va + bytes)
}

/// Where the committed, writable memory that `va` lies in ends, at most `end`; None if `va`
/// is not in such memory. A region found is remembered ([`remembers`]).
/// shortcut: a remembered region that was freed or protected since is written all the same
/// for up to [`ANSWERS`] answers: the write then faults inside the handler, which the guard
/// on view memory opens as it does any write, and which is a crash otherwise (as the
/// unchecked single-line emulation behind this one already is).
fn writable_to(va: usize, end: usize) -> Option<usize> {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, PAGE_EXECUTE_READWRITE, PAGE_READWRITE};
    let remember = remembers();
    if remember {
        let (regions, answers) = WRITABLE.with(Cell::get);
        if let Some(&(_, to)) = regions.iter().find(|&&(from, to)| from <= va && va < to) {
            let next = if answers >= ANSWERS { ([(0, 0); 4], 0) } else { (regions, answers + 1) };
            WRITABLE.with(|w| w.set(next));
            return Some(to.min(end));
        }
    }
    let m = query(va)?;
    if m.State != MEM_COMMIT || m.Protect & (PAGE_READWRITE | PAGE_EXECUTE_READWRITE) == 0 {
        return None;
    }
    let (from, to) = (m.BaseAddress as usize, m.BaseAddress as usize + m.RegionSize);
    if remember {
        WRITABLE.with(|w| {
            let (mut regions, answers) = w.get();
            regions.rotate_right(1);
            regions[0] = (from, to);
            w.set((regions, answers));
        });
    }
    Some(to.min(end))
}

/// An illegal instruction at `ctx.Rip`: a console-only one ([`decode::decode`]) is emulated and
/// stepped over (`CONTINUE_EXECUTION`); anything else returns 0 (the crash report and the title's
/// handlers see it). Written for this project from AMD's and Intel's manuals (what each
/// instruction does) and Microsoft's documented CONTEXT layout.
///
/// # Safety
/// `ctx` is the faulting thread's context, from the exception being dispatched.
pub(crate) unsafe fn emulate(ctx: &mut CONTEXT) -> i32 {
    let rip = ctx.Rip as usize;
    // The instruction's bytes: as many as can be read there, at most one instruction's worth.
    let Some(n) = code_len(rip) else { return 0 };
    // SAFETY: `n` readable bytes of code at `rip`.
    let code = unsafe { std::slice::from_raw_parts(rip as *const u8, n) };
    let decoded = decode::decode(code);
    // A fault taken on bytes another thread has replaced since: the thread runs the new ones.
    if replaced_meanwhile(rip, n, decoded.is_none()) {
        return CONTINUE_EXECUTION;
    }
    let Some(Found { insn: what, len }) = decoded else { return 0 };
    #[cfg(feature = "diagnostics")]
    sites::count(rip, what);
    told_once(what);
    let emulated = EMULATED.fetch_add(1, Relaxed) + 1;
    if emulated.is_power_of_two() && emulated >= 1024 {
        tracing::info!(
            emulated,
            asked = ASKED.load(Relaxed),
            zeroed_mb = ZEROED.load(Relaxed) >> 20,
            "console-only instructions emulated since the start (the times Windows was asked about memory for them, the megabytes clzero zeroed)"
        );
    }
    match what {
        Insn::Ud2 => return 0,
        // The PC's memory is coherent: a write-back has nothing to do. Replaced at this place by
        // a no-op of its length, so that it does not fault here again; stepped over if not.
        Insn::Clwb => {
            // SAFETY (the patch): the instruction's own bytes at `rip`, in the title's code, which
            // stays mapped; the no-op does on this PC what CLWB does, nothing.
            if patches_clwb()
                && let Some(nop) = clwb_nop(&code[..len])
                && unsafe { patch_bytes(rip, &code[..len], &nop) }
            {
                #[cfg(feature = "diagnostics")]
                sites::patched();
            }
        }
        Insn::Clzero { addr32 } => {
            // With an address-size prefix (67) the address is EAX, zero-extended.
            let rax = if addr32 { ctx.Rax & 0xffff_ffff } else { ctx.Rax };
            let line = rax as usize & !63;
            if !writable(line, 64) {
                return 0;
            }
            // SAFETY: 64 writable bytes.
            unsafe { std::ptr::write_bytes(line as *mut u8, 0, 64) };
            ZEROED.fetch_add(64, Relaxed);
        }
        Insn::ClzeroLoop { bound } => {
            // do { clzero [rax]; rax += 64 } while (rax < end), unsigned, as the loop runs.
            let end = register(ctx, bound) as usize;
            let mut rax = ctx.Rax as usize;
            let mut room = 0usize;
            loop {
                let line = rax & !63;
                if line + 64 > room {
                    match writable_to(line, (end.max(rax + 1) + 63) & !63) {
                        Some(to) if to >= line + 64 => room = to,
                        // Not writable: the first line is a fault of the title's; a later one
                        // stops the loop there, and it faults at its CLZERO again.
                        _ if rax == ctx.Rax as usize => return 0,
                        _ => {
                            ctx.Rax = rax as u64;
                            return CONTINUE_EXECUTION;
                        }
                    }
                }
                // SAFETY: a line inside the writable memory found.
                unsafe { std::ptr::write_bytes(line as *mut u8, 0, 64) };
                ZEROED.fetch_add(64, Relaxed);
                rax = rax.wrapping_add(64);
                if rax >= end {
                    break;
                }
            }
            ctx.Rax = rax as u64;
            set_compare_flags(ctx, rax as u64, end as u64);
            // The 12 bytes replaced by a jump to the same loop with plain stores.
            if patches_clzero() && n >= 12 && unsafe { patch_clzero(rip, &code[..12]) } {
                #[cfg(feature = "diagnostics")]
                sites::patched();
            }
        }
        Insn::Rdpru => {
            // ECX 0: MPERF, 1: APERF, counters at the processor's base rate; the time stamp
            // counter stands for both (a title reads their ratio, which is then 1).
            // SAFETY: reads the time stamp counter.
            let t = unsafe { core::arch::x86_64::_rdtsc() };
            let t = if ctx.Rcx as u32 <= 1 { t } else { 0 };
            ctx.Rax = t & 0xffff_ffff;
            ctx.Rdx = t >> 32;
        }
        Insn::Monitorx | Insn::Mwaitx => {
            // A wait the emulation skips; replaced in the code, so it does not fault again.
            if patches_waits()
                && let Some(by) = wait_patch(what)
                && len == 3
                && unsafe { patch(rip, [code[0], code[1], code[2]], by) }
            {
                #[cfg(feature = "diagnostics")]
                sites::patched();
            }
            std::hint::spin_loop();
        }
        Insn::Rdpid { reg } => {
            // SAFETY: a plain query.
            let cpu = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcessorNumber() };
            set_register(ctx, reg, u64::from(cpu));
        }
        Insn::Sse4a { op, xmm, field } => bit_field(ctx, op, xmm, field),
    }
    ctx.Rip += len as u64;
    CONTINUE_EXECUTION
}

/// EXTRQ or INSERTQ on XMM `xmm`, as AMD's manual describes them. The field's length and index
/// come from the immediates, or from bits 5:0 and 13:8 of a quadword of the register that
/// [`Field::Reg`] names: its low one for EXTRQ, its high one for INSERTQ. Only bits 63:0 of
/// `xmm` carry a result; bits 127:64 are cleared, as current AMD parts do.
fn bit_field(ctx: &mut CONTEXT, op: FieldOp, xmm: u8, field: Field) {
    let (len, idx) = match field {
        Field::Imm { len, idx } => (len & 0x3f, idx & 0x3f),
        Field::Reg(n) => {
            let (low, high) = xmm_get(ctx, n);
            control(match op {
                FieldOp::Extract => low,
                FieldOp::Insert { .. } => high,
            })
        }
    };
    let (dst, _) = xmm_get(ctx, xmm);
    let result = match op {
        FieldOp::Extract => decode::extrq(dst, len, idx),
        FieldOp::Insert { from } => decode::insertq(dst, xmm_get(ctx, from).0, len, idx),
    };
    xmm_set(ctx, xmm, result, 0);
}

/// The bit each kind of instruction has in the once-per-kind warning; none for UD2, which is
/// not emulated. Both CLZERO forms (with and without 67) are one kind.
fn kind_bit(insn: Insn) -> Option<u32> {
    let kind = match insn {
        Insn::Clwb => 0,
        Insn::Clzero { .. } => 1,
        Insn::ClzeroLoop { .. } => 2,
        Insn::Rdpru => 3,
        Insn::Monitorx => 4,
        Insn::Mwaitx => 5,
        Insn::Rdpid { .. } => 6,
        Insn::Sse4a { op: FieldOp::Extract, .. } => 7,
        Insn::Sse4a { op: FieldOp::Insert { .. }, .. } => 8,
        Insn::Ud2 => return None,
    };
    Some(1 << kind)
}

/// A warning the first time each kind of console-only instruction is emulated.
fn told_once(insn: Insn) {
    static TOLD: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let Some(bit) = kind_bit(insn) else { return };
    if TOLD.fetch_or(bit, Relaxed) & bit == 0 {
        tracing::warn!(what = ?insn, "a console CPU instruction this CPU lacks: emulated");
    }
}

/// General register `n` of `ctx` in CONTEXT's order (rax, rcx, rdx, rbx, rsp, rbp, rsi, rdi,
/// r8..r15).
fn register(ctx: &CONTEXT, n: u8) -> u64 {
    [
        ctx.Rax, ctx.Rcx, ctx.Rdx, ctx.Rbx, ctx.Rsp, ctx.Rbp, ctx.Rsi, ctx.Rdi, ctx.R8, ctx.R9, ctx.R10, ctx.R11, ctx.R12, ctx.R13,
        ctx.R14, ctx.R15,
    ][usize::from(n & 15)]
}

/// Sets general register `n` of `ctx` (as [`register`] numbers them).
fn set_register(ctx: &mut CONTEXT, n: u8, v: u64) {
    let r = match n & 15 {
        0 => &mut ctx.Rax,
        1 => &mut ctx.Rcx,
        2 => &mut ctx.Rdx,
        3 => &mut ctx.Rbx,
        4 => &mut ctx.Rsp,
        5 => &mut ctx.Rbp,
        6 => &mut ctx.Rsi,
        7 => &mut ctx.Rdi,
        8 => &mut ctx.R8,
        9 => &mut ctx.R9,
        10 => &mut ctx.R10,
        11 => &mut ctx.R11,
        12 => &mut ctx.R12,
        13 => &mut ctx.R13,
        14 => &mut ctx.R14,
        _ => &mut ctx.R15,
    };
    *r = v;
}

/// The flags `cmp a, b` (64 bits) leaves: CF, PF, AF, ZF, SF and OF of `a - b`.
fn set_compare_flags(ctx: &mut CONTEXT, a: u64, b: u64) {
    const CF: u32 = 1;
    const PF: u32 = 1 << 2;
    const AF: u32 = 1 << 4;
    const ZF: u32 = 1 << 6;
    const SF: u32 = 1 << 7;
    const OF: u32 = 1 << 11;
    let r = a.wrapping_sub(b);
    let mut f = ctx.EFlags & !(CF | PF | AF | ZF | SF | OF);
    if a < b {
        f |= CF;
    }
    if (r as u8).count_ones().is_multiple_of(2) {
        f |= PF;
    }
    if (a ^ b ^ r) & 0x10 != 0 {
        f |= AF;
    }
    if r == 0 {
        f |= ZF;
    }
    if r >> 63 != 0 {
        f |= SF;
    }
    if ((a ^ b) & (a ^ r)) >> 63 != 0 {
        f |= OF;
    }
    ctx.EFlags = f;
}

/// Splits an SSE4a control quadword into (field length = bits 5:0, bit index = bits 13:8).
fn control(q: u64) -> (u8, u8) {
    ((q & 0x3f) as u8, ((q >> 8) & 0x3f) as u8)
}

/// Returns (bits 63:0, bits 127:64) of XMMn as saved in the exception context.
fn xmm_get(ctx: &CONTEXT, n: u8) -> (u64, u64) {
    // SAFETY: on x86-64, `Anonymous` overlays the FXSAVE-format register image (`FltSave`) with
    // a view of the same bytes as individual fields; every member is plain integer data, so any
    // bit pattern is a valid `XSAVE_FORMAT`. The exception dispatcher records the floating-point
    // state in the context it hands to handlers, so the XMM slots hold the faulting thread's
    // registers. `n & 0xf` keeps the index inside the 16-entry array.
    let r = unsafe { &ctx.Anonymous.FltSave.XmmRegisters[usize::from(n & 0xf)] };
    (r.Low, r.High as u64)
}

/// Overwrites both halves of XMMn in the exception context; the new values take effect when
/// execution resumes from the context.
fn xmm_set(ctx: &mut CONTEXT, n: u8, low: u64, high: u64) {
    // SAFETY: as in `xmm_get`; writing integers into the FXSAVE image cannot produce an invalid
    // value, and we hold the only borrow of `ctx`.
    let r = unsafe { &mut ctx.Anonymous.FltSave.XmmRegisters[usize::from(n & 0xf)] };
    r.Low = low;
    r.High = high as i64;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_instructions_are_replaced_inside_sixteen_aligned_bytes() {
        let word = u128::from_le_bytes([1, 2, 3, 4, 5, 6, 7, 0x0f, 0x01, 0xfb, 11, 12, 13, 14, 15, 16]);
        let new = with_patch(word, 0x1007, &[0xf3, 0x90, 0x90]).unwrap();
        assert_eq!(new.to_le_bytes(), [1, 2, 3, 4, 5, 6, 7, 0xf3, 0x90, 0x90, 11, 12, 13, 14, 15, 16]);
        assert!(with_patch(word, 0x100d, &[0; 3]).is_some());
        assert!(with_patch(word, 0x100e, &[0; 3]).is_none(), "crosses into the next sixteen");
    }

    /// `monitorx; mwaitx; ret` in a page of its own: each is replaced at its first fault,
    /// and the page is protected as before.
    #[test]
    fn a_wait_faults_once_and_the_page_keeps_its_protection() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_READWRITE, VirtualAlloc, VirtualFree,
            VirtualProtect, VirtualQuery,
        };
        // SAFETY: memory of our own, read, written and run within its page.
        unsafe {
            let page = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE).cast::<u8>();
            assert!(!page.is_null());
            let code = [0x0f, 0x01, 0xfa, 0x0f, 0x01, 0xfb, 0xc3];
            // The first over the end of its aligned eight bytes, as the title's is; and one
            // over the end of its sixteen (at 46), which is left alone.
            std::ptr::copy_nonoverlapping(code.as_ptr(), page.add(6), code.len());
            std::ptr::copy_nonoverlapping(code.as_ptr(), page.add(46), code.len());
            let mut old = 0;
            assert_ne!(VirtualProtect(page.cast(), 4096, PAGE_EXECUTE_READ, &mut old), 0);
            let at = page as usize;
            let mut context: CONTEXT = std::mem::zeroed();
            for rip in [at + 6, at + 9, at + 46] {
                context.Rip = rip as u64;
                assert_eq!(emulate(&mut context), CONTINUE_EXECUTION);
                assert_eq!(context.Rip, rip as u64 + 3);
            }
            if patches_waits() {
                let now = std::slice::from_raw_parts(page.add(6), 7);
                assert_eq!(now, [0x0f, 0x1f, 0x00, 0xf3, 0x90, 0x90, 0xc3]);
                // They run now.
                let run: extern "system" fn() = std::mem::transmute(page.add(6));
                run();
                // A second thread that faulted at the same place meanwhile.
                assert!(patch(at + 6, [0x0f, 0x01, 0xfa], [0x0f, 0x1f, 0x00]));
                assert!(!patch(at + 46, [0x0f, 0x01, 0xfa], [0x0f, 0x1f, 0x00]), "crosses its sixteen bytes");
            }
            assert_eq!(std::slice::from_raw_parts(page.add(46), 3), [0x0f, 0x01, 0xfa]);
            let mut m: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
            VirtualQuery(page.cast(), &mut m, size_of_val(&m));
            assert_eq!(m.Protect, PAGE_EXECUTE_READ);
            VirtualFree(page.cast(), 0, MEM_RELEASE);
        }
    }

    /// CLWB's no-op: `0F 1F /0` with the same prefixes and operand bytes, so just as long; none
    /// with LOCK in front.
    #[test]
    fn clwb_becomes_a_no_op_of_its_length() {
        // clwb [rax]
        assert_eq!(clwb_nop(&[0x66, 0x0f, 0xae, 0x30]).unwrap(), [0x66, 0x0f, 0x1f, 0x00]);
        // clwb [rbx + disp32]
        assert_eq!(clwb_nop(&[0x66, 0x0f, 0xae, 0xb3, 1, 2, 3, 4]).unwrap(), [0x66, 0x0f, 0x1f, 0x83, 1, 2, 3, 4]);
        // clwb fs:[r12]: a segment override, REX.B and a SIB byte.
        assert_eq!(clwb_nop(&[0x64, 0x66, 0x41, 0x0f, 0xae, 0x34, 0x24]).unwrap(), [0x64, 0x66, 0x41, 0x0f, 0x1f, 0x04, 0x24]);
        assert_eq!(clwb_nop(&[0xf0, 0x66, 0x0f, 0xae, 0x30]), None);
    }

    /// `clwb [rax]; ret` in a page of its own: stepped over and replaced at its first fault, after
    /// which it runs, the page protected as before; one over the end of its sixteen aligned bytes
    /// (at 30) is stepped over and left alone.
    #[test]
    fn a_clwb_faults_once() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_READWRITE, VirtualAlloc, VirtualFree,
            VirtualProtect, VirtualQuery,
        };
        // SAFETY: memory of our own, read, written and run within its page.
        unsafe {
            let page = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE).cast::<u8>();
            assert!(!page.is_null());
            let code = [0x66, 0x0f, 0xae, 0x30, 0xc3];
            std::ptr::copy_nonoverlapping(code.as_ptr(), page.add(8), code.len());
            std::ptr::copy_nonoverlapping(code.as_ptr(), page.add(30), code.len());
            let mut old = 0;
            assert_ne!(VirtualProtect(page.cast(), 4096, PAGE_EXECUTE_READ, &mut old), 0);
            let at = page as usize;
            let mut context: CONTEXT = std::mem::zeroed();
            for rip in [at + 8, at + 30] {
                context.Rip = rip as u64;
                assert_eq!(emulate(&mut context), CONTINUE_EXECUTION);
                assert_eq!(context.Rip, rip as u64 + 4);
            }
            if patches_clwb() {
                assert_eq!(std::slice::from_raw_parts(page.add(8), 5), [0x66, 0x0f, 0x1f, 0x00, 0xc3]);
                // It runs now (the no-op touches no memory, whatever rax holds).
                let run: extern "system" fn() = std::mem::transmute(page.add(8));
                run();
            }
            assert_eq!(std::slice::from_raw_parts(page.add(30), 4), [0x66, 0x0f, 0xae, 0x30]);
            let mut m: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
            VirtualQuery(page.cast(), &mut m, size_of_val(&m));
            assert_eq!(m.Protect, PAGE_EXECUTE_READ);
            VirtualFree(page.cast(), 0, MEM_RELEASE);
        }
    }

    /// Two threads fault at one place, and the second one's fault is handled only after the
    /// first one has replaced the instruction: the second resumes where it was, at the new bytes,
    /// for each kind of replacement (a CLWB's no-op, a wait's, a `clzero` loop's jump). A no-op
    /// this module did not write there is not taken for a replacement.
    #[test]
    fn a_fault_on_bytes_replaced_meanwhile_resumes_at_them() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_READWRITE, VirtualAlloc, VirtualFree, VirtualProtect,
        };
        // SAFETY: memory of our own, read and written within its page; none of it is run.
        unsafe {
            let page = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE).cast::<u8>();
            assert!(!page.is_null());
            let at = page as usize;
            let clwb = [0x66, 0x0f, 0xae, 0x30];
            let monitorx = [0x0f, 0x01, 0xfa];
            let clzero_loop = [0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xc8, 0x72, 0xf4];
            let nop = [0x0f, 0x1f, 0x00];
            std::ptr::copy_nonoverlapping(clwb.as_ptr(), page.add(8), clwb.len());
            std::ptr::copy_nonoverlapping(monitorx.as_ptr(), page.add(16), monitorx.len());
            std::ptr::copy_nonoverlapping(clzero_loop.as_ptr(), page.add(32), clzero_loop.len());
            std::ptr::copy_nonoverlapping(nop.as_ptr(), page.add(56), nop.len());
            let mut old = 0;
            assert_ne!(VirtualProtect(page.cast(), 4096, PAGE_EXECUTE_READ, &mut old), 0);
            // The first thread's replacements.
            let to_stub = jump(at + 32, at + 64).unwrap();
            assert!(patch(at + 8, clwb, [0x66, 0x0f, 0x1f, 0x00]));
            assert!(patch(at + 16, monitorx, [0x0f, 0x1f, 0x00]));
            assert!(patch(at + 32, [0x0f, 0x01, 0xfc, 0x48, 0x83], to_stub));
            // The second thread's faults, taken on the old bytes and handled now.
            let mut context: CONTEXT = std::mem::zeroed();
            for rip in [at + 8, at + 16, at + 32] {
                context.Rip = rip as u64;
                assert_eq!(emulate(&mut context), CONTINUE_EXECUTION, "at {:#x}", rip - at);
                assert_eq!(context.Rip, rip as u64, "resumes at the new bytes, at {:#x}", rip - at);
            }
            context.Rip = (at + 56) as u64;
            assert_eq!(emulate(&mut context), 0);
            assert_eq!(context.Rip, (at + 56) as u64);
            VirtualFree(page.cast(), 0, MEM_RELEASE);
        }
    }

    /// A place is noted before its bytes are replaced: a fault there while they are still the
    /// old instruction is emulated as usual (the note alone changes nothing). A replacement that
    /// is not stored leaves no note behind.
    #[test]
    fn a_note_before_the_store_changes_nothing() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_READWRITE, VirtualAlloc, VirtualFree, VirtualProtect,
        };
        // SAFETY: memory of our own, read and written within its page; none of it is run.
        unsafe {
            let page = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE).cast::<u8>();
            assert!(!page.is_null());
            let at = page as usize;
            let clwb = [0x66, 0x0f, 0xae, 0x30];
            let monitorx = [0x0f, 0x01, 0xfa];
            std::ptr::copy_nonoverlapping(clwb.as_ptr(), page.add(8), clwb.len());
            std::ptr::copy_nonoverlapping(monitorx.as_ptr(), page.add(24), monitorx.len());
            let mut old = 0;
            assert_ne!(VirtualProtect(page.cast(), 4096, PAGE_EXECUTE_READ, &mut old), 0);
            // Another thread has noted the place and not yet stored its bytes.
            {
                let _one = PATCHING.lock().unwrap_or_else(|e| e.into_inner());
                assert!(note_replacement(at + 8, &[0x66, 0x0f, 0x1f, 0x00]).is_some());
            }
            let mut context: CONTEXT = std::mem::zeroed();
            context.Rip = (at + 8) as u64;
            assert_eq!(emulate(&mut context), CONTINUE_EXECUTION);
            assert_eq!(context.Rip, (at + 12) as u64, "emulated and stepped over");
            // Replacing a MWAITX where a MONITORX is: not stored, and not noted.
            assert!(!patch(at + 24, [0x0f, 0x01, 0xfb], [0xf3, 0x90, 0x90]));
            assert_eq!(replacement_at(at + 24), None);
            context.Rip = (at + 24) as u64;
            assert_eq!(emulate(&mut context), CONTINUE_EXECUTION);
            assert_eq!(context.Rip, (at + 27) as u64, "emulated and stepped over");
            VirtualFree(page.cast(), 0, MEM_RELEASE);
        }
    }

    /// `clzero` loops run as plain stores: the lines they name are zero and no other byte,
    /// and the pointer, the scratch register and the flags come out as from the loop.
    #[test]
    fn a_clzero_loop_becomes_plain_stores() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree};
        // Against rdx (rm rax, reg rdx) and against rcx, the scratch register.
        for (cmp, by) in [([0x48, 0x39, 0xd0], 2), ([0x48, 0x39, 0xc8], 1), ([0x4c, 0x39, 0xc0], 8)] {
            // SAFETY: memory of our own, written and run inside it.
            unsafe {
                let page = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
                assert_ne!(page, 0);
                // A function of (start, end): the start in rax, the end in its register, the
                // loop at 16, and what rax became.
                let mut head = vec![0x48, 0x89, 0xc8]; // mov rax, rcx
                match by {
                    1 => head.extend([0x48, 0x89, 0xd1]),  // mov rcx, rdx
                    8 => head.extend([0x49, 0x89, 0xd0]),  // mov r8, rdx
                    _ => {}
                }
                head.resize(16, 0x90);
                let mut code = head;
                code.extend([0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40]);
                code.extend(cmp);
                code.extend([0x72, 0xf4]);
                code.push(0xc3);
                std::ptr::copy_nonoverlapping(code.as_ptr(), page as *mut u8, code.len());
                let mut context: CONTEXT = std::mem::zeroed();
                let mut block = vec![0xaau8; 64 * 8 + 64];
                let base = block.as_mut_ptr() as usize;
                let first = base.next_multiple_of(64);
                // The fault itself: emulated whole, and replaced.
                context.Rip = page as u64 + 16;
                context.Rax = first as u64;
                context.Rdx = first as u64 + 128;
                context.Rcx = context.Rdx;
                context.R8 = context.Rdx;
                assert_eq!(emulate(&mut context), CONTINUE_EXECUTION);
                assert_eq!((context.Rip, context.Rax), (page as u64 + 28, first as u64 + 128));
                if patches_clzero() {
                    assert_eq!(*((page + 16) as *const u8), 0xe9, "a jump");
                    block.fill(0xaa);
                    let run: extern "system" fn(usize, usize) -> usize = std::mem::transmute(page);
                    // From inside a line to inside the third: whole lines, one past the end.
                    assert_eq!(run(first + 8, first + 130), first + 8 + 128);
                    let at = first - base;
                    assert!(block[at..at + 128].iter().all(|&b| b == 0));
                    assert!(block[..at].iter().chain(&block[at + 128..]).all(|&b| b == 0xaa));
                    // An end at the start: one line.
                    block.fill(0xaa);
                    assert_eq!(run(first, first), first + 64);
                    assert!(block[at..at + 64].iter().all(|&b| b == 0) && block[at + 64] == 0xaa);
                }
                VirtualFree(page as *mut _, 0, MEM_RELEASE);
            }
        }
        assert!(clzero_stub(0x1000, 0x2000, [0x48, 0x39, 0xc0]).is_none(), "against rax itself");
        assert!(jump(0x1000, 0x9000_0000_0000).is_none(), "out of reach");
    }
}
