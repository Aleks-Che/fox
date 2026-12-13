//! Keeps the title running past the instructions of its console build that this PC's processor
//! cannot execute. Each of them stops the title with STATUS_ILLEGAL_INSTRUCTION; the vectored
//! handler passes that fault to [`emulate`], which does the instruction's work on the saved
//! context and resumes after it, and, where it can, rewrites the busiest ones in place (CLWB,
//! MONITORX and MWAITX, the `clzero` zeroing loops, which run from a title's first frames) so
//! that they stop faulting.
//!
//! A second thread can fault before the first replaces an instruction, but reach the handler
//! after the replacement is installed. Take a snapshot under the patch lock and resume only
//! through a replacement recorded at that address whose bytes still match.

#[path = "console_insn_decode.rs"]
mod decode;

use decode::{Field, FieldOp, Found, Insn};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use windows_sys::Win32::System::Diagnostics::Debug::CONTEXT;

const CONTINUE_EXECUTION: i32 = -1;

/// Whether what Windows said about memory is remembered per thread (the regions it found
/// writable, the code bytes it found readable) and not asked again at every emulated
/// instruction. On by default; `VICTORY_CLZERO_ASK=1` asks every time, as before.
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
/// again. On by default; `VICTORY_PATCH_WAITS=0` emulates each time, as before.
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

/// Whether `clzero` loops are patched (at load time via [`patch_clzero_loops`]
/// and lazily on first fault via [`patch_clzero`]). On by default;
/// `VICTORY_PATCH_CLZERO=0` (or `off`) keeps pure VEH emulation.
fn patches_clzero() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("VICTORY_PATCH_CLZERO")
            .and_then(|v| v.into_string().ok())
            .is_none_or(|v| {
                let v = v.trim();
                v != "0" && !v.eq_ignore_ascii_case("off")
            })
    })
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
    if !matches!(cmp[0], 0x48 | 0x4c)
        || cmp[1] != 0x39
        || cmp[2] & 0xc7 != 0xc0
        || (cmp[0] == 0x48 && cmp[2] == 0xc0)
    {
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

/// Whether SSE4a `extrq` / `insertq` with immediate length and index are replaced the first
/// time they fault by a jump to the same operation in SSE2 ([`sse4a_stub`]).
///
/// Off by default (`VICTORY_PATCH_SSE4A=1` turns it on): on Intel, a second thread that
/// reaches the instruction while the first is replacing it can still race; emulating each time
/// never crashes this way.
fn patches_sse4a() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PATCH_SSE4A").is_some_and(|v| v == "1"))
}

/// `op xmm(reg), xmm(rm)` with `prefix`.
fn xmm_rr(prefix: u8, op: &[u8], reg: u8, rm: u8) -> Vec<u8> {
    let rex = 0x40 | (reg >> 3 & 1) << 2 | (rm >> 3 & 1);
    let mut code = vec![prefix];
    if rex != 0x40 {
        code.push(rex);
    }
    code.push(0x0f);
    code.extend(op);
    code.push(0xc0 | (reg & 7) << 3 | (rm & 7));
    code
}

/// `op xmm(reg), [rsp]` with `prefix`.
fn xmm_rsp(prefix: u8, op: u8, reg: u8) -> Vec<u8> {
    let mut code = vec![prefix];
    if reg >= 8 {
        code.push(0x44);
    }
    code.extend([0x0f, op, 0x04 | (reg & 7) << 3, 0x24]);
    code
}

/// SSE4a `extrq` / `insertq` with immediate length and index as SSE2 code at `stub`, then a
/// jump back past the `len` bytes of the instruction at `at`: the low quadword as
/// [`decode::extrq`] / [`decode::insertq`] give it, the high one zeroed, as the emulation does.
/// Registers other than the destination and the flags come out unchanged (`insertq` borrows a
/// third XMM register, kept on the stack meanwhile).
fn sse4a_stub(at: usize, len: usize, what: Insn, stub: usize) -> Option<Vec<u8>> {
    let ones = |l: u8| match l & 63 {
        0 => u64::MAX,
        l => (1u64 << l) - 1,
    };
    // (instruction end, constant index) of each `pand xmm, [rip + constant]`.
    let mut fix = Vec::new();
    let mut code = Vec::new();
    let pand_const = |code: &mut Vec<u8>, fix: &mut Vec<(usize, usize)>, reg: u8, k: usize| {
        code.push(0x66);
        if reg >= 8 {
            code.push(0x44);
        }
        code.extend([0x0f, 0xdb, 0x05 | (reg & 7) << 3, 0, 0, 0, 0]);
        fix.push((code.len(), k));
    };
    let consts: Vec<u64> = match what {
        Insn::Sse4a {
            op: FieldOp::Extract,
            xmm: dst,
            field: Field::Imm { len: l, idx },
        } => {
            let mut shift = xmm_rr(0x66, &[0x73], 2, dst); // psrlq dst, idx
            shift.push(idx & 63);
            code.extend(shift);
            pand_const(&mut code, &mut fix, dst, 0);
            vec![ones(l)]
        }
        Insn::Sse4a {
            op: FieldOp::Insert { from: src },
            xmm: dst,
            field: Field::Imm { len: l, idx },
        } => {
            let idx = idx & 63;
            let field = ones(l) << idx;
            let t = (0..16).find(|&r| r != dst && r != src)?;
            code.extend([0x48, 0x8d, 0x64, 0x24, 0xf0]); // lea rsp, [rsp - 16]
            code.extend(xmm_rsp(0xf3, 0x7f, t)); // movdqu [rsp], t
            code.extend(xmm_rr(0x66, &[0x6f], t, src)); // movdqa t, src
            pand_const(&mut code, &mut fix, t, 0);
            let mut shift = xmm_rr(0x66, &[0x73], 6, t); // psllq t, idx
            shift.push(idx);
            code.extend(shift);
            pand_const(&mut code, &mut fix, dst, 1);
            code.extend(xmm_rr(0x66, &[0xeb], dst, t)); // por dst, t
            code.extend(xmm_rsp(0xf3, 0x6f, t)); // movdqu t, [rsp]
            code.extend([0x48, 0x8d, 0x64, 0x24, 0x10]); // lea rsp, [rsp + 16]
            vec![ones(l), !field]
        }
        _ => return None,
    };
    code.extend(jump(stub + code.len(), at + len)?);
    // The constants 16-aligned (`pand` from memory wants it; the stub starts 16-aligned).
    code.resize(code.len().next_multiple_of(16), 0xcc);
    let base = code.len();
    for c in &consts {
        code.extend(c.to_le_bytes());
        code.extend(0u64.to_le_bytes());
    }
    for (end, k) in fix {
        let rel = i32::try_from(base + 16 * k - end).ok()?;
        code[end - 4..end].copy_from_slice(&rel.to_le_bytes());
    }
    Some(code)
}

/// Replaces the SSE4a instruction at `at`, whose `len` bytes are `code`, by a jump to its
/// [`sse4a_stub`]: whether it did.
///
/// # Safety
/// `at` is in the title's code, which stays mapped.
unsafe fn patch_sse4a(at: usize, code: &[u8], what: Insn) -> bool {
    let len = code.len();
    if !(5..=8).contains(&len) || (at & 15) + len > 16 {
        return false;
    }
    let Some(stub) = put_stub(at, |stub| sse4a_stub(at, len, what, stub)) else {
        return false;
    };
    let Some(jump) = jump(at, stub) else {
        return false;
    };
    let mut new = [0x90u8; 8];
    new[..5].copy_from_slice(&jump);
    // SAFETY: the title's code, where the instruction just faulted; the stub does what it does.
    unsafe { patch(at, code, &new[..len], stub) }
}

/// Room for [`clzero_stub`]s and [`sse4a_stub`]s near the title's code: every region we
/// reserved, with the bytes used in it. A region that cannot reach a later `at` is kept, not
/// freed or overwritten: code already jumps to its stubs. We reserve another region near that
/// address instead.
static STUBS: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());
pub(crate) const STUBS_LEN: usize = 64 << 10;

/// Writes the stub `body` builds for its address into a [`STUBS`] region within reach of a
/// `jmp rel32` at `at` (a new region when none is): where it is.
fn put_stub(at: usize, body: impl FnOnce(usize) -> Option<Vec<u8>>) -> Option<usize> {
    let reach = |place: usize| jump(at, place).is_some() && jump(at, place + STUBS_LEN).is_some();
    let mut stubs = STUBS.lock().unwrap_or_else(|e| e.into_inner());
    let room = match stubs
        .iter()
        .position(|&(place, used)| reach(place) && used + 256 <= STUBS_LEN)
    {
        Some(i) => i,
        None => {
            stubs.push((near(at)?, 0));
            stubs.len() - 1
        }
    };
    let (place, used) = &mut stubs[room];
    let stub = *place + *used;
    let body = body(stub)?;
    if *used + body.len() > STUBS_LEN {
        return None;
    }
    // SAFETY: inside the memory made for it, which nothing runs yet.
    unsafe { std::ptr::copy_nonoverlapping(body.as_ptr(), stub as *mut u8, body.len()) };
    if !flush_code(stub, body.len()) {
        return None;
    }
    *used += body.len().next_multiple_of(16);
    Some(stub)
}

/// Memory for code within reach of a `jmp rel32` at `at`.
pub(crate) fn near(at: usize) -> Option<usize> {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc,
    };
    let at = at & !0xffff;
    (0x10_0000..0x7000_0000)
        .step_by(0x10_0000)
        .flat_map(|d| [at.checked_sub(d), at.checked_add(d)])
        .flatten()
        .find_map(|place| {
            // SAFETY: reserves free memory at that address or fails.
            let got = unsafe {
                VirtualAlloc(
                    place as *const _,
                    STUBS_LEN,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_EXECUTE_READWRITE,
                )
            } as usize;
            (got != 0).then_some(got)
        })
}

/// Zeroes the 64-byte line at `line` with ordinary stores, for a line [`writable`] refused that
/// is committed or reserved all the same: write-protected on purpose, as the write-watch guards
/// over title memory make it (`victory-gpu`'s `watch`), whose vectored handler opens a guarded
/// block for the title's own stores. False, with nothing written, for free memory: the
/// exception stays the title's.
///
/// # Safety
/// The title owns the line, as it owns the line of the instruction being emulated.
unsafe fn zero_through_fault(line: usize) -> bool {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE};
    let Some(m) = query(line) else {
        return false;
    };
    if m.State != MEM_COMMIT && m.State != MEM_RESERVE {
        return false;
    }
    let words = line as *mut u64;
    for i in 0..8 {
        // SAFETY: see the function's contract; a fault here is resolved by the runtime's
        // handlers or ends the run, as the title's own store would.
        unsafe { words.add(i).write_volatile(0) };
    }
    true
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
    // Verify the loop form before taking any stub room: an unsupported form faults on every
    // pass and would otherwise reserve regions repeatedly.
    if (at & 15) + 5 > 16 || clzero_stub(at, at, [x, y, z]).is_none() {
        return false;
    }
    let cmp = [x, y, z];
    let (stub, jump) = {
        let mut stubs = STUBS.lock().unwrap_or_else(|e| e.into_inner());
        let mut chosen = None;
        for (i, (place, used)) in stubs.iter().enumerate() {
            if *used >= STUBS_LEN {
                continue;
            }
            let stub = *place + *used;
            let Some(body) = clzero_stub(at, stub, cmp) else {
                continue;
            };
            if body.len() > STUBS_LEN - *used {
                continue;
            }
            let Some(jump) = jump(at, stub) else {
                continue;
            };
            chosen = Some((i, body, jump));
            break;
        }
        if chosen.is_none() {
            let Some(place) = near(at) else {
                return false;
            };
            let pair = (clzero_stub(at, place, cmp), jump(at, place));
            stubs.push((place, 0));
            let (Some(body), Some(jump)) = pair else {
                return false;
            };
            chosen = Some((stubs.len() - 1, body, jump));
        }
        let Some((i, body, jump)) = chosen else {
            return false;
        };
        let (place, used) = &mut stubs[i];
        let stub = *place + *used;
        // SAFETY: inside the memory made for it, which nothing runs yet.
        unsafe { std::ptr::copy_nonoverlapping(body.as_ptr(), stub as *mut u8, body.len()) };
        if !flush_code(stub, body.len()) {
            return false;
        }
        *used += body.len().next_multiple_of(16);
        (stub, jump)
    };
    // SAFETY: the title's code, where the loop just faulted; its stub is ready.
    unsafe { patch(at, &[a, b, c, d, e], &jump, stub) }
}

/// The aligned 16 bytes `word` around address `at` with the bytes at `at` replaced; `None`
/// where they do not all lie in those 16.
fn with_patch(word: u128, at: usize, patch: &[u8]) -> Option<u128> {
    let offset = at & 15;
    if offset + patch.len() > 16 {
        return None;
    }
    let mut bytes = word.to_le_bytes();
    bytes[offset..offset + patch.len()].copy_from_slice(patch);
    Some(u128::from_le_bytes(bytes))
}

struct Replacement {
    bytes: Box<[u8]>,
    resume: usize,
}

/// Serialises changing code protection, publishing replacements, and reading fault bytes.
static PATCHING: Mutex<BTreeMap<usize, Replacement>> = Mutex::new(BTreeMap::new());

fn flush_code(at: usize, len: usize) -> bool {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: a cache flush for the current process; the address is not a Rust reference.
    unsafe { FlushInstructionCache(GetCurrentProcess(), at as *const _, len) != 0 }
}

/// Replaces the bytes at `at`, which are `was`, by `new`, in one store that other threads
/// see whole: whether they are replaced now (not where they cross 16 aligned bytes, or the page
/// cannot be written).
///
/// # Safety
/// `at` is in code that stays mapped, and `new` and `resume` do for it what `was` does.
/// Any stub at `resume` has already been written and flushed.
unsafe fn patch(at: usize, was: &[u8], new: &[u8], resume: usize) -> bool {
    use std::sync::atomic::Ordering::SeqCst;
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};
    let len = new.len();
    if len != was.len() || (at & 15) + len > 16 || !std::is_x86_feature_detected!("cmpxchg16b") {
        return false;
    }
    let mut installed = PATCHING.lock().unwrap_or_else(|e| e.into_inner());
    let word = (at & !15) as *mut u128;
    let here = (at & 15)..(at & 15) + len;
    let mut old = 0u32;
    // SAFETY: the aligned 16 bytes around the instruction lie in one page of mapped code, made
    // writable for the store and put back; the processor has the instruction (asked above).
    unsafe {
        if VirtualProtect(word.cast(), 16, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return false;
        }
        // What is there (zeros are replaced by zeros).
        let mut now = std::arch::x86_64::cmpxchg16b(word, 0, 0, SeqCst, SeqCst);
        let done = loop {
            let bytes = &now.to_le_bytes()[here.clone()];
            let Some(next) = (bytes == was).then(|| with_patch(now, at, new)).flatten() else {
                break false;
            };
            let there = std::arch::x86_64::cmpxchg16b(word, now, next, SeqCst, SeqCst);
            if there == now {
                break true;
            }
            now = there;
        };
        VirtualProtect(word.cast(), 16, old, &mut old);
        if !done {
            return false;
        }
    }
    // Even if the flush fails, the bytes were written and late faults must recognise them.
    let _ = flush_code(at, len);
    installed.insert(
        at,
        Replacement {
            bytes: new.into(),
            resume,
        },
    );
    true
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
    const NAMES: [&str; 8] = [
        "other",
        "clwb",
        "monitorx",
        "mwaitx",
        "clzero",
        "clzero loop",
        "rdpru",
        "extrq/insertq",
    ];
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
        let mut i = (at ^ (at >> 9)) % SITES.len();
        for _ in 0..8 {
            let s = &SITES[i];
            let there = s
                .0
                .compare_exchange(0, at, Relaxed, Relaxed)
                .unwrap_or_else(|there| there);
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
        let mut all: Vec<(u64, usize, usize)> = SITES
            .iter()
            .map(|s| {
                (
                    s.2.swap(0, Relaxed),
                    s.0.load(Relaxed),
                    s.1.load(Relaxed),
                )
            })
            .filter(|s| s.0 > 0)
            .collect();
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
        let top: Vec<String> = all
            .iter()
            .take(8)
            .map(|s| format!("{:#x} {} {:.0}", s.1, NAMES[s.2], s.0 as f64 / seconds))
            .collect();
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
fn writable_to(va: usize, end: usize) -> Option<usize> {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, PAGE_EXECUTE_READWRITE, PAGE_READWRITE,
    };
    let remember = remembers();
    if remember {
        let (regions, answers) = WRITABLE.with(Cell::get);
        if let Some(&(_, to)) = regions.iter().find(|&&(from, to)| from <= va && va < to) {
            let next = if answers >= ANSWERS {
                ([(0, 0); 4], 0)
            } else {
                (regions, answers + 1)
            };
            WRITABLE.with(|w| w.set(next));
            return Some(to.min(end));
        }
    }
    let m = query(va)?;
    if m.State != MEM_COMMIT || m.Protect & (PAGE_READWRITE | PAGE_EXECUTE_READWRITE) == 0 {
        return None;
    }
    let (from, to) = (
        m.BaseAddress as usize,
        m.BaseAddress as usize + m.RegionSize,
    );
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

/// An illegal instruction at `ctx.Rip`: a console-only one is emulated and stepped over
/// (`CONTINUE_EXECUTION`); anything else returns 0 (the crash report and the title's handlers
/// see it).
///
/// # Safety
/// `ctx` is the faulting thread's context, from the exception being dispatched.
pub(crate) unsafe fn emulate(ctx: &mut CONTEXT) -> i32 {
    let rip = ctx.Rip as usize;
    let Some(n) = code_len(rip) else {
        return 0;
    };
    let mut snapshot = [0u8; 16];
    let code = &mut snapshot[..n];
    {
        let installed = PATCHING.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: `n` bytes at `rip` are readable; the patch lock excludes our code writes.
        unsafe { std::ptr::copy_nonoverlapping(rip as *const u8, code.as_mut_ptr(), n) };
        if let Some(replacement) = installed.get(&rip)
            && code.starts_with(&replacement.bytes)
        {
            // Enter a jump's stub directly, or retry the now-replaced inline instruction.
            ctx.Rip = replacement.resume as u64;
            return CONTINUE_EXECUTION;
        }
    }
    let Some(Found { insn: what, len }) = decode::decode(code) else {
        return 0;
    };
    told_once(what, rip);
    #[cfg(feature = "diagnostics")]
    if what != Insn::Ud2 {
        sites::count(rip, what);
    }
    match what {
        Insn::Ud2 => return 0,
        // The PC's memory is coherent: a write-back has nothing to do. Replaced at this place by
        // a multi-byte no-op of its exact length, so that it does not fault here again.
        Insn::Clwb => {
            if patches_clwb()
                && let Some(nop) = clwb_nop(&code[..len])
                // SAFETY: the title's code, where the instruction just faulted; the no-op does
                // on this PC what CLWB does, nothing.
                && unsafe { patch(rip, &code[..len], &nop, rip) }
            {
                #[cfg(feature = "diagnostics")]
                sites::patched();
            }
        }
        Insn::Monitorx | Insn::Mwaitx => {
            // Without a prefix, so 3 bytes: replaced, the next pass does not fault.
            if len == 3
                && patches_waits()
                && let Some(new) = wait_patch(what)
                // SAFETY: the title's code, where the instruction just faulted; both
                // replacements are waits that wait for nothing, as the emulation is.
                && unsafe { patch(rip, &code[..len], &new, rip) }
            {
                #[cfg(feature = "diagnostics")]
                sites::patched();
            }
            std::hint::spin_loop();
        }
        Insn::Clzero { addr32 } => {
            // With an address-size prefix (67) the address is EAX, zero-extended.
            let line = (if addr32 {
                ctx.Rax & 0xffff_ffff
            } else {
                ctx.Rax
            } as usize)
                & !63;
            if writable(line, 64) {
                // SAFETY: the 64-byte line is committed and writable.
                unsafe { std::ptr::write_bytes(line as *mut u8, 0, 64) };
            } else if !unsafe { zero_through_fault(line) } {
                return 0; // free memory: the real instruction faults there too
            }
            ZEROED.fetch_add(64, Relaxed);
        }
        Insn::ClzeroLoop { bound } => {
            // The whole `clzero; add rax,40h; cmp rax,end; jb` loop at once
            // (and not again: the next time it is plain stores).
            if len == 12
                && patches_clzero()
                // SAFETY: the title's code, where the loop's first instruction just faulted.
                && unsafe { patch_clzero(rip, &code[..12]) }
            {
                #[cfg(feature = "diagnostics")]
                sites::patched();
            }
            let end = register(ctx, bound) as usize;
            let start = ctx.Rax as usize;
            // A pass zeroes the whole line `rax` is in, wherever in it, and the test comes
            // after it: lines are zeroed past an `end` inside one, and one is for an `end`
            // not above the start.
            const MOST: usize = (2 << 30) / 64;
            let wanted = if end > start {
                (end - start).div_ceil(64)
            } else {
                1
            };
            let passes = wanted.min(MOST);
            let first = start & !63;
            let Some(stop) = first.checked_add(passes * 64) else {
                return 0;
            };
            let mut at = first;
            while at < stop {
                let Some(to) = writable_to(at, stop) else {
                    break;
                };
                // SAFETY: committed and writable from `at` to `to`.
                unsafe { std::ptr::write_bytes(at as *mut u8, 0, to - at) };
                at = to;
            }
            let mut done = (at - first) / 64;
            if done == 0 {
                // Its first line is not writable: that line through a fault
                // ([`zero_through_fault`]), and the loop goes on after it.
                // SAFETY: the line the loop's instruction zeroes.
                if !unsafe { zero_through_fault(first) } {
                    return 0;
                }
                done = 1;
            }
            ZEROED.fetch_add((done * 64) as u64, Relaxed);
            ctx.Rax = ctx.Rax.wrapping_add((done * 64) as u64);
            if done < wanted {
                // What follows is not writable (or the block is huge): the loop goes on
                // there (the same instruction again), where the real one faults too.
                return CONTINUE_EXECUTION;
            }
            ctx.EFlags = ctx.EFlags & !crate::crash::CMP_FLAGS
                | crate::crash::cmp_flags(ctx.Rax, end as u64);
        }
        Insn::Rdpru => {
            let mut v = 0i64;
            // SAFETY: a valid out pointer.
            unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut v) };
            let v = if ctx.Rcx as u32 <= 1 { v as u64 } else { 0 };
            ctx.Rax = v & 0xffff_ffff;
            ctx.Rdx = v >> 32;
        }
        Insn::Rdpid { reg } => {
            // SAFETY: no preconditions.
            let cpu = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcessorNumber() };
            set_register(ctx, reg, u64::from(cpu));
        }
        Insn::Sse4a { op, xmm, field } => {
            if matches!(field, Field::Imm { .. })
                && patches_sse4a()
                // SAFETY: the title's code, where the instruction just faulted.
                && unsafe { patch_sse4a(rip, &code[..len], what) }
            {
                #[cfg(feature = "diagnostics")]
                sites::patched();
            }
            bit_field(ctx, op, xmm, field);
        }
    }
    ctx.Rip += len as u64;
    // How often this runs at all (each one is an exception: a trip into Windows and back).
    let emulated = EMULATED.fetch_add(1, Relaxed) + 1;
    if emulated >= 1 << 16 && emulated.is_power_of_two() {
        tracing::info!(
            emulated,
            asked = ASKED.load(Relaxed),
            zeroed_mb = ZEROED.load(Relaxed) >> 20,
            "console CPU instructions emulated so far, the times Windows was asked about memory for them, and what clzero loops zeroed"
        );
    }
    CONTINUE_EXECUTION
}

/// EXTRQ or INSERTQ on XMM `xmm`, as AMD's manual describes them.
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

/// The bit each kind of instruction has in the once-per-kind warning; none for UD2.
fn kind_bit(insn: Insn) -> Option<u32> {
    let kind = match insn {
        Insn::Clwb => 0,
        Insn::Clzero { .. } => 1,
        Insn::ClzeroLoop { .. } => 2,
        Insn::Rdpru => 3,
        Insn::Monitorx => 4,
        Insn::Mwaitx => 5,
        Insn::Rdpid { .. } => 6,
        Insn::Sse4a {
            op: FieldOp::Extract,
            ..
        } => 7,
        Insn::Sse4a {
            op: FieldOp::Insert { .. },
            ..
        } => 8,
        Insn::Ud2 => return None,
    };
    Some(1 << kind)
}

/// A warning the first time each kind of console-only instruction is emulated.
fn told_once(insn: Insn, at: usize) {
    static TOLD: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let Some(bit) = kind_bit(insn) else {
        return;
    };
    if TOLD.fetch_or(bit, Relaxed) & bit == 0 {
        tracing::warn!(
            instruction = ?insn,
            at = format_args!("{at:#x}"),
            "a console CPU instruction this CPU lacks: emulated (logged once)"
        );
    }
}

/// General register `n` of `ctx` in CONTEXT's order (rax, rcx, rdx, rbx, rsp, rbp, rsi, rdi,
/// r8..r15).
fn register(ctx: &CONTEXT, n: u8) -> u64 {
    [
        ctx.Rax, ctx.Rcx, ctx.Rdx, ctx.Rbx, ctx.Rsp, ctx.Rbp, ctx.Rsi, ctx.Rdi, ctx.R8, ctx.R9,
        ctx.R10, ctx.R11, ctx.R12, ctx.R13, ctx.R14, ctx.R15,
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

/// Splits an SSE4a control quadword into (field length = bits 5:0, bit index = bits 13:8).
fn control(q: u64) -> (u8, u8) {
    ((q & 0x3f) as u8, ((q >> 8) & 0x3f) as u8)
}

/// Returns (bits 63:0, bits 127:64) of XMMn as saved in the exception context.
fn xmm_get(ctx: &CONTEXT, n: u8) -> (u64, u64) {
    // SAFETY: the exception dispatcher captures CONTEXT_FLOATING_POINT; every field is integer data.
    let r = unsafe { &ctx.Anonymous.FltSave.XmmRegisters[usize::from(n & 0xf)] };
    (r.Low, r.High as u64)
}

/// Overwrites both halves of XMMn in the exception context.
fn xmm_set(ctx: &mut CONTEXT, n: u8, low: u64, high: u64) {
    // SAFETY: as in `xmm_get`.
    let r = unsafe { &mut ctx.Anonymous.FltSave.XmmRegisters[usize::from(n & 0xf)] };
    r.Low = low;
    r.High = high as i64;
}

// ---------------------------------------------------------------------------
// Load-time `clzero` loop pre-patching (ported from VODKA `console_insn.rs`,
// GPL-3.0-or-later, enhanced so the unaligned cold path also runs natively
// via `mov rcx, rax; and rcx, -64` with zero VEH traps).
// ---------------------------------------------------------------------------

const SCN_MEM_EXECUTE: u32 = 0x2000_0000;
/// Stride between consecutive limit-register thunks: `16 * 256 == 4096`, so
/// all 14 thunks fit inside a single 4 KiB `PAGE_EXECUTE_READ` page.
const ZERO_THUNK_SIZE: usize = 256;
const THUNK_STATS_PAGE_OFFSET: usize = 4096;
const THUNK_ALIGNED_HITS_OFFSET: usize = 0;
const THUNK_UNALIGNED_FALLBACKS_OFFSET: usize = 64;
const LOOP_SCAN_WINDOW: usize = 64;

static THUNK_STATS_PAGES: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// Returns `(aligned_hits, unaligned_hits)` recorded across all load-time
/// `clzero` zeroing thunks when diagnostic counters are enabled, or `(0, 0)`.
pub fn clzero_thunk_stats() -> (u64, u64) {
    let pages = THUNK_STATS_PAGES.lock().unwrap_or_else(|e| e.into_inner());
    let mut aligned = 0u64;
    let mut unaligned = 0u64;
    for &page in pages.iter() {
        // SAFETY: each entry is a leaked 4 KiB read-write stats page owned by us.
        unsafe {
            aligned = aligned.saturating_add(
                AtomicU64::from_ptr((page + THUNK_ALIGNED_HITS_OFFSET) as *mut u64).load(Relaxed),
            );
            unaligned = unaligned.saturating_add(
                AtomicU64::from_ptr((page + THUNK_UNALIGNED_FALLBACKS_OFFSET) as *mut u64)
                    .load(Relaxed),
            );
        }
    }
    (aligned, unaligned)
}

/// Whether the host processor natively implements AMD's `CLZERO` instruction
/// (CPUID leaf `0x8000_0008`, EBX bit 0).
pub(crate) fn host_has_clzero() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        let max_ext = std::arch::x86_64::__cpuid(0x8000_0000).eax;
        if max_ext < 0x8000_0008 {
            return false;
        }
        let ext = std::arch::x86_64::__cpuid(0x8000_0008);
        ext.ebx & 1 != 0
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

fn clzero_stats_env_enabled() -> bool {
    std::env::var_os("VICTORY_CLZERO_STATS")
        .and_then(|v| v.into_string().ok())
        .is_some_and(|v| {
            let v = v.trim();
            v == "1"
                || v.eq_ignore_ascii_case("on")
                || v.eq_ignore_ascii_case("true")
                || v.eq_ignore_ascii_case("yes")
        })
}

fn clzero_stats_enabled() -> bool {
    cfg!(feature = "diagnostics") || clzero_stats_env_enabled()
}

fn maybe_start_clzero_stats_reporter() {
    if !clzero_stats_env_enabled() {
        return;
    }
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("clzero-stats".into())
            .spawn(|| {
                let mut last = (0u64, 0u64, 0u64);
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(10));
                    let (aligned, unaligned) = clzero_thunk_stats();
                    let emulated = EMULATED.load(Relaxed);
                    if (aligned, unaligned, emulated) == last {
                        continue;
                    }
                    last = (aligned, unaligned, emulated);
                    let total = aligned.saturating_add(unaligned);
                    let aligned_pct = if total > 0 {
                        (aligned as f64) * 100.0 / (total as f64)
                    } else {
                        0.0
                    };
                    tracing::info!(
                        aligned_hits = aligned,
                        unaligned_hits = unaligned,
                        aligned_pct = format_args!("{aligned_pct:.4}%"),
                        veh_emulated = emulated,
                        veh_asked = ASKED.load(Relaxed),
                        "clzero thunk stats"
                    );
                }
            });
    });
}

fn fill_nops(mut buf: &mut [u8]) {
    const NOPS: [&[u8]; 9] = [
        &[0x90],
        &[0x66, 0x90],
        &[0x0F, 0x1F, 0x00],
        &[0x0F, 0x1F, 0x40, 0x00],
        &[0x0F, 0x1F, 0x44, 0x00, 0x00],
        &[0x66, 0x0F, 0x1F, 0x44, 0x00, 0x00],
        &[0x0F, 0x1F, 0x80, 0x00, 0x00, 0x00, 0x00],
        &[0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
        &[0x66, 0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
    ];
    while !buf.is_empty() {
        let n = buf.len().min(NOPS.len());
        buf[..n].copy_from_slice(NOPS[n - 1]);
        buf = &mut buf[n..];
    }
}

fn emit_lock_inc_rip(code: &mut Vec<u8>, thunk_offset: usize, counter_off: usize) {
    let next_rip = thunk_offset + code.len() + 8;
    let disp = i32::try_from(counter_off as i64 - next_rip as i64)
        .expect("clzero thunk counter within rip-rel32 reach");
    code.extend_from_slice(&[0xF0, 0x48, 0xFF, 0x05]);
    code.extend_from_slice(&disp.to_le_bytes());
}

/// Builds a native x86-64 leaf zeroing thunk for a `clzero; add rax, 0x40;
/// cmp rax, limit; jb` loop.
///
/// - Fast path (`rax & 63 == 0`): zero-stack leaf loop using eight aligned
///   `mov qword ptr [rax + 8*k], 0` stores, leaving `rax` and `EFLAGS`
///   identical to the original loop and preserving every other register.
/// - Cold path (`rax & 63 != 0`): saves `rcx`, computes `rcx = rax & -64`,
///   and executes the exact same 64-byte store loop natively (no `clzero`,
///   zero `#UD` VEH traps!), comparing against `[rsp]` when `limit == rcx`
///   (`1`) and restoring `rcx` via `pop rcx` (which preserves `EFLAGS`).
fn build_zero_loop_thunk(
    limit: u8,
    thunk_offset: usize,
    stats_page_offset: Option<usize>,
) -> Vec<u8> {
    debug_assert!(limit != 0 && limit != 4 && limit < 16);
    let cmp_rex = 0x48u8 | ((limit >> 3) << 2);
    let cmp_modrm = 0xC0u8 | ((limit & 7) << 3);

    let mut code = Vec::with_capacity(192);
    // test al, 0x3f; jnz .unaligned
    code.extend_from_slice(&[0xA8, 0x3F, 0x75, 0x00]);
    let jnz_disp_at = code.len() - 1;

    if let Some(stats_off) = stats_page_offset {
        emit_lock_inc_rip(&mut code, thunk_offset, stats_off + THUNK_ALIGNED_HITS_OFFSET);
    }

    // Hot aligned path: zero stack traffic.
    let aligned_start = code.len();
    code.extend_from_slice(&[0x48, 0xC7, 0x00, 0, 0, 0, 0]);
    for off in [8u8, 16, 24, 32, 40, 48, 56] {
        code.extend_from_slice(&[0x48, 0xC7, 0x40, off, 0, 0, 0, 0]);
    }
    code.extend_from_slice(&[0x48, 0x83, 0xC0, 0x40]); // add rax, 0x40
    code.extend_from_slice(&[cmp_rex, 0x39, cmp_modrm]); // cmp rax, limit
    let aligned_rel = i8::try_from((aligned_start as isize) - ((code.len() as isize) + 2))
        .expect("aligned loop back-edge fits rel8");
    code.extend_from_slice(&[0x72, aligned_rel as u8]); // jb .aligned_loop
    code.push(0xC3); // ret

    // Cold unaligned path: native cache-line-aligned stores, zero VEH trap.
    let unaligned_entry = code.len();
    let jnz_rel = i8::try_from((unaligned_entry as isize) - ((jnz_disp_at as isize) + 1))
        .expect("unaligned jump fits rel8");
    code[jnz_disp_at] = jnz_rel as u8;
    if let Some(stats_off) = stats_page_offset {
        emit_lock_inc_rip(
            &mut code,
            thunk_offset,
            stats_off + THUNK_UNALIGNED_FALLBACKS_OFFSET,
        );
    }
    code.push(0x51); // push rcx
    code.extend_from_slice(&[0x48, 0x89, 0xC1]); // mov rcx, rax
    code.extend_from_slice(&[0x48, 0x83, 0xE1, 0xC0]); // and rcx, -64
    let unaligned_loop_start = code.len();
    code.extend_from_slice(&[0x48, 0xC7, 0x01, 0, 0, 0, 0]); // mov qword ptr [rcx], 0
    for off in [8u8, 16, 24, 32, 40, 48, 56] {
        code.extend_from_slice(&[0x48, 0xC7, 0x41, off, 0, 0, 0, 0]); // mov qword ptr [rcx + off], 0
    }
    code.extend_from_slice(&[0x48, 0x83, 0xC1, 0x40]); // add rcx, 0x40
    code.extend_from_slice(&[0x48, 0x83, 0xC0, 0x40]); // add rax, 0x40
    if limit == 1 {
        // `rcx` is saved at `[rsp]`: compare `rax` against the original `rcx`.
        code.extend_from_slice(&[0x48, 0x3B, 0x04, 0x24]); // cmp rax, qword ptr [rsp]
    } else {
        code.extend_from_slice(&[cmp_rex, 0x39, cmp_modrm]); // cmp rax, limit
    }
    let unaligned_rel = i8::try_from((unaligned_loop_start as isize) - ((code.len() as isize) + 2))
        .expect("unaligned loop back-edge fits rel8");
    code.extend_from_slice(&[0x72, unaligned_rel as u8]); // jb .unaligned_loop
    code.push(0x59); // pop rcx (preserves EFLAGS)
    code.push(0xC3); // ret

    debug_assert!(code.len() <= ZERO_THUNK_SIZE);
    code
}

fn emit_zero_thunks(block: *mut u8, with_stats: bool) -> anyhow::Result<usize> {
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READ, VirtualProtect};
    let stats_off = with_stats.then_some(THUNK_STATS_PAGE_OFFSET);
    // SAFETY: `block` is a freshly allocated writable block of 4096 (or 8192) bytes.
    unsafe {
        std::ptr::write_bytes(block, 0xCC, 4096);
        if with_stats {
            std::ptr::write_bytes(block.add(THUNK_STATS_PAGE_OFFSET), 0, 4096);
        }
    }
    for reg in 1..16u8 {
        if reg == 4 {
            continue;
        }
        let thunk_offset = usize::from(reg) * ZERO_THUNK_SIZE;
        let code = build_zero_loop_thunk(reg, thunk_offset, stats_off);
        // SAFETY: `thunk_offset + code.len() <= 4096`, inside the writable code page.
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), block.add(thunk_offset), code.len());
        }
    }
    let mut old = 0;
    // SAFETY: page 0 of our own allocation; page 1 (if present) stays read-write for stats.
    if unsafe { VirtualProtect(block as _, 4096, PAGE_EXECUTE_READ, &mut old) } == 0 {
        anyhow::bail!(
            "VirtualProtect(clzero thunks) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    let _ = flush_code(block as usize, 4096);
    Ok(block as usize)
}

/// Decodes a `clzero; add rax, 0x40; cmp rax, limit; jb` loop starting at
/// `bytes[0]` (address `ip`) using `iced-x86`, returning `(total_len, limit_reg)`.
fn match_zero_loop(bytes: &[u8], ip: u64) -> Option<(usize, u8)> {
    use iced_x86::{Code, Decoder, DecoderError, DecoderOptions, OpKind, Register};

    let mut decoder = Decoder::with_ip(64, bytes, ip, DecoderOptions::NONE);
    let mut next_ins = || {
        let ins = decoder.decode();
        (decoder.last_error() != DecoderError::NoMoreBytes
            && decoder.last_error() != DecoderError::InvalidInstruction)
            .then_some(ins)
    };
    let clz = next_ins()?;
    if clz.code() != Code::Clzeroq {
        return None;
    }
    let add = next_ins()?;
    let adds_64 = matches!(
        add.code(),
        Code::Add_rm64_imm8 | Code::Add_rm64_imm32 | Code::Add_RAX_imm32
    ) && add.op0_kind() == OpKind::Register
        && add.op0_register() == Register::RAX
        && add.try_immediate(1).is_ok_and(|v| v == 64);
    if !adds_64 {
        return None;
    }
    let cmp = next_ins()?;
    let limit = match cmp.code() {
        Code::Cmp_rm64_r64 | Code::Cmp_r64_rm64
            if cmp.op0_kind() == OpKind::Register
                && cmp.op1_kind() == OpKind::Register
                && cmp.op0_register() == Register::RAX
                && cmp.op1_register() != Register::RAX
                && cmp.op1_register().is_gpr64() =>
        {
            cmp.op1_register().number() as u8
        }
        _ => return None,
    };
    if limit == 0 || limit == 4 || limit >= 16 {
        return None;
    }
    let jb = next_ins()?;
    if !matches!(jb.code(), Code::Jb_rel8_64 | Code::Jb_rel32_64) || jb.near_branch_target() != ip {
        return None;
    }
    let len = usize::try_from(jb.next_ip().checked_sub(ip)?).ok()?;
    (len >= 5 && len <= bytes.len()).then_some((len, limit))
}

fn find_zero_loops(code: &[u8], at: usize) -> Vec<(usize, usize, u8)> {
    let mut sites = Vec::new();
    let mut i = 0;
    while i + 12 <= code.len() {
        if code[i] == 0x0F && code[i + 1] == 0x01 && code[i + 2] == 0xFC {
            if i > 0 && code[i - 1] == 0x67 {
                i += 3;
                continue;
            }
            let end = (i + LOOP_SCAN_WINDOW).min(code.len());
            if let Some((len, limit)) = match_zero_loop(&code[i..end], (at + i) as u64)
                && i + len <= code.len()
            {
                sites.push((i, len, limit));
                i += len;
                continue;
            }
        }
        i += 1;
    }
    sites
}

fn patch_zero_loop_sites(
    code: &mut [u8],
    at: usize,
    thunks: usize,
    sites: &[(usize, usize, u8)],
) -> anyhow::Result<usize> {
    for &(off, len, limit) in sites {
        let target = thunks + usize::from(limit) * ZERO_THUNK_SIZE;
        let rel = target as i64 - (at + off + 5) as i64;
        let Ok(rel) = i32::try_from(rel) else {
            anyhow::bail!("clzero thunk out of rel32 reach");
        };
        code[off] = 0xE8;
        code[off + 1..off + 5].copy_from_slice(&rel.to_le_bytes());
        fill_nops(&mut code[off + 5..off + len]);
    }
    Ok(sites.len())
}

/// On hosts without native `CLZERO`, pre-patches every `clzero` zeroing loop in
/// executable sections of the freshly mapped image into a `call` to a native
/// register-preserving leaf zeroing thunk before any title threads start,
/// eliminating `#UD` VEH traps for both aligned and unaligned addresses.
///
/// # Safety
/// `base` is the mapped image described by `info`, and no title code is
/// running in it yet.
pub(crate) unsafe fn patch_clzero_loops(
    base: usize,
    info: &victory_pe::ImageInfo,
) -> anyhow::Result<usize> {
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};

    if host_has_clzero() {
        return Ok(0);
    }
    maybe_start_clzero_stats_reporter();
    if !patches_clzero() {
        return Ok(0);
    }
    let mut section_sites: Vec<(usize, usize, Vec<(usize, usize, u8)>)> = Vec::new();
    for section in info
        .sections
        .iter()
        .filter(|s| s.characteristics & SCN_MEM_EXECUTE != 0)
    {
        let start = base + section.rva as usize;
        let len = (section.virtual_size as usize)
            .min(info.size_of_image.saturating_sub(section.rva) as usize);
        if len < 12 {
            continue;
        }
        // SAFETY: executable section of the mapped image; no title thread runs yet.
        let code = unsafe { std::slice::from_raw_parts(start as *const u8, len) };
        let sites = find_zero_loops(code, start);
        if !sites.is_empty() {
            section_sites.push((start, len, sites));
        }
    }
    if section_sites.is_empty() {
        return Ok(0);
    }
    let with_stats = clzero_stats_enabled();
    let block_len = if with_stats { 8192 } else { 4096 };
    let block = crate::tls::near_block(base, info.size_of_image as usize, block_len)?;
    let thunks = emit_zero_thunks(block, with_stats)?;
    if with_stats {
        THUNK_STATS_PAGES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(thunks + THUNK_STATS_PAGE_OFFSET);
    }
    let mut patched = 0;
    for (start, len, sites) in section_sites {
        let mut old = 0;
        // SAFETY: mapped executable section of the title image; no title thread runs yet.
        if unsafe { VirtualProtect(start as _, len, PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
            anyhow::bail!(
                "VirtualProtect(clzero code) failed: {}",
                std::io::Error::last_os_error()
            );
        }
        // SAFETY: writable now, and exclusive until title threads start.
        let code = unsafe { std::slice::from_raw_parts_mut(start as *mut u8, len) };
        let res = patch_zero_loop_sites(code, start, thunks, &sites);
        // SAFETY: restoring the section's original protection and flushing I-cache.
        unsafe {
            VirtualProtect(start as _, len, old, &mut old);
        }
        let _ = flush_code(start, len);
        patched += res?;
    }
    tracing::info!(
        patched,
        stats = with_stats,
        "clzero: pre-patched zeroing loops into native leaf thunks"
    );
    Ok(patched)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn untrack(range: std::ops::Range<usize>) {
        PATCHING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|at, _| !range.contains(at));
    }

    #[test]
    fn late_faults_resume_only_through_the_exact_installed_replacement() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree,
        };
        if !std::is_x86_feature_detected!("cmpxchg16b") {
            return;
        }
        let cases: &[(&[u8], bool, bool)] = &[
            (&[0xf2, 0x0f, 0x78, 0xc2, 3, 5], true, patches_sse4a()),
            (&[0x66, 0x0f, 0x78, 0xc3, 7, 9], true, patches_sse4a()),
            (&[0x0f, 0x01, 0xfa], false, patches_waits()),
            (&[0x0f, 0x01, 0xfb], false, patches_waits()),
            (
                &[0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xd0, 0x72, 0xf4],
                true,
                patches_clzero(),
            ),
            (&[0x66, 0x0f, 0xae, 0x31], false, patches_clwb()),
        ];
        #[repr(align(64))]
        struct Line([u8; 64]);
        let mut line = Line([0xff; 64]);
        // SAFETY: the test owns the code page and the writable line used by the emulation.
        unsafe {
            let page = VirtualAlloc(
                std::ptr::null(),
                4096,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_EXECUTE_READWRITE,
            )
            .cast::<u8>();
            assert!(!page.is_null());
            for (i, &(insn, jumps, enabled)) in cases.iter().enumerate() {
                if !enabled {
                    continue;
                }
                let site = page.add(0x600 + 32 * i);
                let untracked = site.add(16);
                let rip = site as u64;
                std::ptr::copy_nonoverlapping(insn.as_ptr(), site, insn.len());
                let mut first: CONTEXT = std::mem::zeroed();
                first.Rip = rip;
                first.Rax = line.0.as_mut_ptr() as u64;
                first.Rdx = first.Rax + 64;
                let mut late = first;
                assert_eq!(emulate(&mut first), CONTINUE_EXECUTION);
                assert_eq!(first.Rip, rip + insn.len() as u64);

                let patch_len = if insn.len() == 12 { 5 } else { insn.len() };
                let bytes = std::slice::from_raw_parts(site, patch_len).to_vec();
                let resume = if jumps {
                    assert_eq!(bytes[0], 0xe9);
                    let rel = i32::from_le_bytes(bytes[1..5].try_into().unwrap());
                    (rip + 5).wrapping_add_signed(i64::from(rel))
                } else {
                    assert_ne!(bytes, insn);
                    rip
                };
                assert_eq!(emulate(&mut late), CONTINUE_EXECUTION, "{insn:02x?}");
                assert_eq!(late.Rip, resume);

                std::ptr::copy_nonoverlapping(bytes.as_ptr(), untracked, bytes.len());
                late.Rip = untracked as u64;
                assert_eq!(
                    emulate(&mut late),
                    0,
                    "same replacement bytes at an untracked site"
                );
                site.add(patch_len - 1).write(0xcc);
                late.Rip = rip;
                assert_eq!(emulate(&mut late), 0, "different bytes at a tracked site");
                PATCHING
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&(site as usize));
            }
            VirtualFree(page.cast(), 0, MEM_RELEASE);
        }
    }

    #[test]
    fn wait_instructions_are_replaced_inside_sixteen_aligned_bytes() {
        let word = u128::from_le_bytes([
            1, 2, 3, 4, 5, 6, 7, 0x0f, 0x01, 0xfb, 11, 12, 13, 14, 15, 16,
        ]);
        let new = with_patch(word, 0x1007, &[0xf3, 0x90, 0x90]).unwrap();
        assert_eq!(
            new.to_le_bytes(),
            [1, 2, 3, 4, 5, 6, 7, 0xf3, 0x90, 0x90, 11, 12, 13, 14, 15, 16]
        );
        assert!(with_patch(word, 0x100d, &[0; 3]).is_some());
        assert!(
            with_patch(word, 0x100e, &[0; 3]).is_none(),
            "crosses into the next sixteen"
        );
    }

    /// `monitorx; mwaitx; ret` in a page of its own: each is replaced at its first fault,
    /// and the page is protected as before.
    #[test]
    fn a_wait_faults_once_and_the_page_keeps_its_protection() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ,
            PAGE_READWRITE, VirtualAlloc, VirtualFree, VirtualProtect, VirtualQuery,
        };
        // SAFETY: memory of our own, read, written and run within its page.
        unsafe {
            let page =
                VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE)
                    .cast::<u8>();
            assert!(!page.is_null());
            let code = [0x0f, 0x01, 0xfa, 0x0f, 0x01, 0xfb, 0xc3];
            // The first over the end of its aligned eight bytes; and one over the end of its
            // sixteen (at 46), which is left alone.
            std::ptr::copy_nonoverlapping(code.as_ptr(), page.add(6), code.len());
            std::ptr::copy_nonoverlapping(code.as_ptr(), page.add(46), code.len());
            let mut old = 0;
            assert_ne!(
                VirtualProtect(page.cast(), 4096, PAGE_EXECUTE_READ, &mut old),
                0
            );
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
                assert!(
                    !patch(
                        at + 46,
                        &[0x0f, 0x01, 0xfa],
                        &[0x0f, 0x1f, 0x00],
                        at + 46
                    ),
                    "crosses its sixteen bytes"
                );
            }
            assert_eq!(
                std::slice::from_raw_parts(page.add(46), 3),
                [0x0f, 0x01, 0xfa]
            );
            let mut m: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
            VirtualQuery(page.cast(), &mut m, size_of_val(&m));
            assert_eq!(m.Protect, PAGE_EXECUTE_READ);
            untrack(at..at + 4096);
            VirtualFree(page.cast(), 0, MEM_RELEASE);
        }
    }

    /// CLWB's no-op: `0F 1F /0` with the same prefixes and operand bytes, so just as long; none
    /// with LOCK in front.
    #[test]
    fn clwb_becomes_a_no_op_of_its_length() {
        // clwb [rax]
        assert_eq!(
            clwb_nop(&[0x66, 0x0f, 0xae, 0x30]).unwrap(),
            [0x66, 0x0f, 0x1f, 0x00]
        );
        // clwb [rbx + disp32]
        assert_eq!(
            clwb_nop(&[0x66, 0x0f, 0xae, 0xb3, 1, 2, 3, 4]).unwrap(),
            [0x66, 0x0f, 0x1f, 0x83, 1, 2, 3, 4]
        );
        // clwb fs:[r12]: a segment override, REX.B and a SIB byte.
        assert_eq!(
            clwb_nop(&[0x64, 0x66, 0x41, 0x0f, 0xae, 0x34, 0x24]).unwrap(),
            [0x64, 0x66, 0x41, 0x0f, 0x1f, 0x04, 0x24]
        );
        assert_eq!(clwb_nop(&[0xf0, 0x66, 0x0f, 0xae, 0x30]), None);
    }

    /// `clwb [rax]; ret` in a page of its own: stepped over and replaced at its first fault, after
    /// which it runs, the page protected as before; one over the end of its sixteen aligned bytes
    /// (at 30) is stepped over and left alone.
    #[test]
    fn a_clwb_faults_once() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ,
            PAGE_READWRITE, VirtualAlloc, VirtualFree, VirtualProtect, VirtualQuery,
        };
        // SAFETY: memory of our own, read, written and run within its page.
        unsafe {
            let page =
                VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE)
                    .cast::<u8>();
            assert!(!page.is_null());
            let code = [0x66, 0x0f, 0xae, 0x30, 0xc3];
            std::ptr::copy_nonoverlapping(code.as_ptr(), page.add(8), code.len());
            std::ptr::copy_nonoverlapping(code.as_ptr(), page.add(30), code.len());
            let mut old = 0;
            assert_ne!(
                VirtualProtect(page.cast(), 4096, PAGE_EXECUTE_READ, &mut old),
                0
            );
            let at = page as usize;
            let mut context: CONTEXT = std::mem::zeroed();
            for rip in [at + 8, at + 30] {
                context.Rip = rip as u64;
                assert_eq!(emulate(&mut context), CONTINUE_EXECUTION);
                assert_eq!(context.Rip, rip as u64 + 4);
            }
            if patches_clwb() {
                assert_eq!(
                    std::slice::from_raw_parts(page.add(8), 5),
                    [0x66, 0x0f, 0x1f, 0x00, 0xc3]
                );
                // It runs now (the no-op touches no memory, whatever rax holds).
                let run: extern "system" fn() = std::mem::transmute(page.add(8));
                run();
            }
            assert_eq!(
                std::slice::from_raw_parts(page.add(30), 4),
                [0x66, 0x0f, 0xae, 0x30]
            );
            let mut m: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
            VirtualQuery(page.cast(), &mut m, size_of_val(&m));
            assert_eq!(m.Protect, PAGE_EXECUTE_READ);
            untrack(at..at + 4096);
            VirtualFree(page.cast(), 0, MEM_RELEASE);
        }
    }

    /// A `clzero` on a line that is committed but write-protected, as the write watch guards
    /// title memory, zeroes it through a fault the guard resolves ([`zero_through_fault`]),
    /// alone and as the first line of the 12-byte loop. On free memory it is still the title's.
    #[test]
    fn clzero_on_a_guarded_line_goes_through_the_guard() {
        use std::sync::atomic::AtomicUsize;
        use windows_sys::Win32::Foundation::STATUS_ACCESS_VIOLATION;
        use windows_sys::Win32::System::Diagnostics::Debug::{
            AddVectoredExceptionHandler, EXCEPTION_POINTERS, RemoveVectoredExceptionHandler,
        };
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, PAGE_READONLY,
            PAGE_READWRITE, VirtualAlloc, VirtualFree, VirtualProtect,
        };
        static GUARDED: AtomicUsize = AtomicUsize::new(0);
        static OPENED: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "system" fn guard(info: *mut EXCEPTION_POINTERS) -> i32 {
            // SAFETY: Windows hands the handler a valid record.
            let record = unsafe { &*(*info).ExceptionRecord };
            let page = GUARDED.load(Relaxed);
            let at = record.ExceptionInformation[1];
            if record.ExceptionCode == STATUS_ACCESS_VIOLATION
                && page != 0
                && (page..page + 4096).contains(&at)
            {
                let mut old = 0;
                // SAFETY: the test's own page.
                unsafe { VirtualProtect(page as *const _, 4096, PAGE_READWRITE, &mut old) };
                OPENED.fetch_add(1, Relaxed);
                return CONTINUE_EXECUTION;
            }
            0
        }
        // SAFETY: memory and code of our own; the handler only acts on the guarded page.
        unsafe {
            let code = VirtualAlloc(
                std::ptr::null(),
                4096,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_EXECUTE_READWRITE,
            ) as usize;
            let page = VirtualAlloc(
                std::ptr::null(),
                4096,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            ) as usize;
            assert!(code != 0 && page != 0);
            let guard_on = |page: usize| {
                std::ptr::write_bytes(page as *mut u8, 0xaa, 4096);
                let mut old = 0;
                assert_ne!(
                    VirtualProtect(page as *const _, 4096, PAGE_READONLY, &mut old),
                    0
                );
                GUARDED.store(page, Relaxed);
            };
            let handler = AddVectoredExceptionHandler(1, Some(guard));
            assert!(!handler.is_null());
            let bytes = |at: usize, n: usize| std::slice::from_raw_parts(at as *const u8, n).to_vec();

            // Alone: the line `rax` is in.
            std::ptr::copy_nonoverlapping(
                [0x0f, 0x01, 0xfc, 0xc3].as_ptr(),
                (code + 16) as *mut u8,
                4,
            );
            guard_on(page);
            let mut context: CONTEXT = std::mem::zeroed();
            context.Rip = code as u64 + 16;
            context.Rax = page as u64 + 64 + 8;
            let opened = OPENED.load(Relaxed);
            assert_eq!(
                emulate(&mut context),
                CONTINUE_EXECUTION,
                "a clzero on a guarded line"
            );
            assert_eq!(context.Rip, code as u64 + 19);
            assert!(OPENED.load(Relaxed) > opened, "through the guard");
            assert!(bytes(page + 64, 64).iter().all(|&b| b == 0));
            assert!(
                bytes(page, 64)
                    .iter()
                    .chain(&bytes(page + 128, 4096 - 128))
                    .all(|&b| b == 0xaa)
            );

            // The 12-byte loop against rdx, its first line guarded: that line, then the loop
            // goes on at the next one (the same instruction again).
            std::ptr::copy_nonoverlapping(
                [
                    0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xd0, 0x72, 0xf4, 0xc3,
                ]
                .as_ptr(),
                (code + 32) as *mut u8,
                13,
            );
            guard_on(page);
            let mut context: CONTEXT = std::mem::zeroed();
            context.Rip = code as u64 + 32;
            context.Rax = page as u64;
            context.Rdx = page as u64 + 192;
            assert_eq!(
                emulate(&mut context),
                CONTINUE_EXECUTION,
                "a clzero loop whose first line is guarded"
            );
            assert_eq!(
                context.Rax,
                page as u64 + 64,
                "the first line, then the loop goes on"
            );
            assert!(bytes(page, 64).iter().all(|&b| b == 0));

            RemoveVectoredExceptionHandler(handler);
            GUARDED.store(0, Relaxed);
            // Free memory: the exception stays the title's.
            VirtualFree(page as *mut _, 0, MEM_RELEASE);
            let mut context: CONTEXT = std::mem::zeroed();
            context.Rip = code as u64 + 16;
            context.Rax = page as u64;
            assert_eq!(emulate(&mut context), 0, "a clzero on free memory");
            untrack(code..code + 4096);
            VirtualFree(code as *mut _, 0, MEM_RELEASE);
        }
    }

    /// `clzero` loops run as plain stores: the lines they name are zero and no other byte,
    /// and the pointer, the scratch register and the flags come out as from the loop.
    #[test]
    fn a_clzero_loop_becomes_plain_stores() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree,
        };
        // Against rdx (rm rax, reg rdx) and against rcx, the scratch register.
        for (cmp, by) in [
            ([0x48, 0x39, 0xd0], 2),
            ([0x48, 0x39, 0xc8], 1),
            ([0x4c, 0x39, 0xc0], 8),
        ] {
            // SAFETY: memory of our own, written and run inside it.
            unsafe {
                let page = VirtualAlloc(
                    std::ptr::null(),
                    4096,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_EXECUTE_READWRITE,
                ) as usize;
                assert_ne!(page, 0);
                let mut head = vec![0x48, 0x89, 0xc8]; // mov rax, rcx
                match by {
                    1 => head.extend([0x48, 0x89, 0xd1]), // mov rcx, rdx
                    8 => head.extend([0x49, 0x89, 0xd0]), // mov r8, rdx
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
                context.Rip = page as u64 + 16;
                context.Rax = first as u64;
                context.Rdx = first as u64 + 128;
                context.Rcx = context.Rdx;
                context.R8 = context.Rdx;
                assert_eq!(emulate(&mut context), CONTINUE_EXECUTION);
                assert_eq!(
                    (context.Rip, context.Rax),
                    (page as u64 + 28, first as u64 + 128)
                );
                if patches_clzero() {
                    assert_eq!(*((page + 16) as *const u8), 0xe9, "a jump");
                    block.fill(0xaa);
                    let run: extern "system" fn(usize, usize) -> usize = std::mem::transmute(page);
                    assert_eq!(run(first + 8, first + 130), first + 8 + 128);
                    let at = first - base;
                    assert!(block[at..at + 128].iter().all(|&b| b == 0));
                    assert!(
                        block[..at]
                            .iter()
                            .chain(&block[at + 128..])
                            .all(|&b| b == 0xaa)
                    );
                    block.fill(0xaa);
                    assert_eq!(run(first, first), first + 64);
                    assert!(block[at..at + 64].iter().all(|&b| b == 0) && block[at + 64] == 0xaa);
                }
                untrack(page..page + 4096);
                VirtualFree(page as *mut _, 0, MEM_RELEASE);
            }
        }
        assert!(
            clzero_stub(0x1000, 0x2000, [0x48, 0x39, 0xc0]).is_none(),
            "against rax itself"
        );
    }

    /// `extrq` / `insertq` with immediates run as SSE2 after their first fault: the result is
    /// the emulation's, and the borrowed register and the others come out as they went in.
    #[test]
    fn an_sse4a_instruction_becomes_sse2() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree,
        };
        let (a, b, c) = (
            [0x0123_4567_89ab_cdefu64, 0x1111_2222_3333_4444],
            [0xfedc_ba98_7654_3210u64, 0x5555_6666_7777_8888],
            [7u64, 9],
        );
        let cases: [([u8; 6], [[u64; 2]; 3]); 6] = [
            (
                [0xf2, 0x0f, 0x78, 0xc1, 16, 16],
                [[decode::insertq(a[0], b[0], 16, 16), 0], b, c],
            ),
            (
                [0xf2, 0x0f, 0x78, 0xc8, 8, 4],
                [a, [decode::insertq(b[0], a[0], 8, 4), 0], c],
            ),
            (
                [0xf2, 0x0f, 0x78, 0xc0, 4, 60],
                [[decode::insertq(a[0], a[0], 4, 60), 0], b, c],
            ),
            ([0xf2, 0x0f, 0x78, 0xc1, 0, 0], [[b[0], 0], b, c]),
            (
                [0x66, 0x0f, 0x78, 0xc0, 12, 8],
                [[decode::extrq(a[0], 12, 8), 0], b, c],
            ),
            (
                [0x66, 0x0f, 0x78, 0xc1, 0, 3],
                [a, [decode::extrq(b[0], 0, 3), 0], c],
            ),
        ];
        for (insn, want) in cases {
            // SAFETY: memory of our own, written and run inside it.
            unsafe {
                let page = VirtualAlloc(
                    std::ptr::null(),
                    4096,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_EXECUTE_READWRITE,
                ) as usize;
                assert_ne!(page, 0);
                let mut code = vec![
                    0xf3, 0x0f, 0x6f, 0x01, 0xf3, 0x0f, 0x6f, 0x0a, 0xf3, 0x41, 0x0f, 0x6f, 0x10,
                ];
                code.resize(16, 0x90);
                code.extend(insn);
                code.extend([
                    0xf3, 0x0f, 0x7f, 0x01, 0xf3, 0x0f, 0x7f, 0x0a, 0xf3, 0x41, 0x0f, 0x7f, 0x10,
                    0xc3,
                ]);
                std::ptr::copy_nonoverlapping(code.as_ptr(), page as *mut u8, code.len());
                let mut context: CONTEXT = std::mem::zeroed();
                context.Rip = page as u64 + 16;
                assert_eq!(emulate(&mut context), CONTINUE_EXECUTION);
                assert_eq!(context.Rip, page as u64 + 22);
                if patches_sse4a() {
                    assert_eq!(*((page + 16) as *const u8), 0xe9, "a jump");
                    let (mut x0, mut x1, mut x2) = (a, b, c);
                    let run: extern "system" fn(*mut [u64; 2], *mut [u64; 2], *mut [u64; 2]) =
                        std::mem::transmute(page);
                    run(&mut x0, &mut x1, &mut x2);
                    assert_eq!([x0, x1, x2], want, "{insn:02x?}");
                }
                untrack(page..page + 4096);
                VirtualFree(page as *mut _, 0, MEM_RELEASE);
            }
        }
        let insertq = Insn::Sse4a {
            op: FieldOp::Insert { from: 1 },
            xmm: 0,
            field: Field::Reg(1),
        };
        assert!(
            sse4a_stub(0x1000, 4, insertq, 0x2000).is_none(),
            "the register form is not replaced"
        );
        assert!(jump(0x1000, 0x9000_0000_0000).is_none(), "out of reach");
    }

    /// `clzero` loops more than 2 GiB apart are each replaced.
    #[test]
    fn clzero_loops_far_apart_are_each_replaced() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree,
        };
        const MEM_TOP_DOWN: u32 = 0x0010_0000;
        if !std::is_x86_feature_detected!("cmpxchg16b") {
            return;
        }
        let mut code = vec![0x48, 0x89, 0xc8];
        code.resize(16, 0x90);
        code.extend([
            0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xd0, 0x72, 0xf4, 0xc3,
        ]);
        // SAFETY: memory of our own, written and run inside it.
        unsafe {
            let low = VirtualAlloc(
                std::ptr::null(),
                4096,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_EXECUTE_READWRITE,
            ) as usize;
            let high = VirtualAlloc(
                std::ptr::null(),
                4096,
                MEM_COMMIT | MEM_RESERVE | MEM_TOP_DOWN,
                PAGE_EXECUTE_READWRITE,
            ) as usize;
            assert!(low != 0 && high != 0);
            assert!(
                high.abs_diff(low) > 1 << 32,
                "{low:#x} and {high:#x} are within reach of each other"
            );
            for page in [high, low] {
                std::ptr::copy_nonoverlapping(code.as_ptr(), page as *mut u8, code.len());
                assert!(
                    patch_clzero(page + 16, &code[16..28]),
                    "the loop at {:#x}",
                    page + 16
                );
                assert_eq!(
                    *((page + 16) as *const u8),
                    0xe9,
                    "a jump at {:#x}",
                    page + 16
                );
                let mut block = vec![0xaau8; 64 * 4];
                let base = block.as_mut_ptr() as usize;
                let first = base.next_multiple_of(64);
                let run: extern "system" fn(usize, usize) -> usize = std::mem::transmute(page);
                assert_eq!(run(first, first + 128), first + 128);
                let at = first - base;
                assert!(block[at..at + 128].iter().all(|&b| b == 0));
                assert!(
                    block[..at]
                        .iter()
                        .chain(&block[at + 128..])
                        .all(|&b| b == 0xaa)
                );
                untrack(page..page + 4096);
            }
            VirtualFree(low as *mut _, 0, MEM_RELEASE);
            VirtualFree(high as *mut _, 0, MEM_RELEASE);
        }
    }

    /// A loop of a form the stub lacks takes no room.
    #[test]
    fn a_loop_the_stub_cannot_take_reserves_no_room() {
        let code = [
            0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xc0, 0x72, 0xf4,
        ];
        assert_eq!(
            decode::decode(&code),
            Some(Found {
                insn: Insn::ClzeroLoop { bound: 0 },
                len: 12,
            })
        );
        let page = [0u8; 64];
        let at = (page.as_ptr() as usize).next_multiple_of(16);
        let regions = || STUBS.lock().unwrap_or_else(|e| e.into_inner()).len();
        let before = regions();
        for _ in 0..50 {
            // SAFETY: nothing is written at `at` for a loop that is not replaced.
            assert!(!unsafe { patch_clzero(at, &code) });
        }
        let more = regions() - before;
        assert!(
            more < 10,
            "{more} regions reserved for a loop that was not replaced"
        );
    }

    #[test]
    fn zero_loop_thunks_decode_cleanly_for_all_limit_regs_without_clzero() {
        use iced_x86::{Code, Decoder, DecoderError, DecoderOptions};
        for with_stats in [false, true] {
            let stats_off = with_stats.then_some(THUNK_STATS_PAGE_OFFSET);
            for reg in 1..16u8 {
                if reg == 4 {
                    continue;
                }
                let thunk_offset = usize::from(reg) * ZERO_THUNK_SIZE;
                let bytes = build_zero_loop_thunk(reg, thunk_offset, stats_off);
                assert!(bytes.len() <= ZERO_THUNK_SIZE, "reg={reg} len={}", bytes.len());
                let base_ip = 0x10_0000u64;
                let mut dec = Decoder::with_ip(
                    64,
                    &bytes,
                    base_ip + thunk_offset as u64,
                    DecoderOptions::NONE,
                );
                let mut inc_targets = Vec::new();
                while dec.can_decode() {
                    let ins = dec.decode();
                    assert_ne!(
                        dec.last_error(),
                        DecoderError::InvalidInstruction,
                        "reg={reg} invalid instruction"
                    );
                    assert_ne!(
                        ins.code(),
                        Code::Clzeroq,
                        "unaligned cold path must be native with zero VEH traps (reg={reg})"
                    );
                    if ins.code() == Code::Inc_rm64 && ins.has_lock_prefix() {
                        inc_targets.push(ins.ip_rel_memory_address() - base_ip);
                    }
                }
                if with_stats {
                    assert_eq!(
                        inc_targets,
                        vec![
                            (THUNK_STATS_PAGE_OFFSET + THUNK_ALIGNED_HITS_OFFSET) as u64,
                            (THUNK_STATS_PAGE_OFFSET + THUNK_UNALIGNED_FALLBACKS_OFFSET) as u64,
                        ],
                        "reg={reg} stats counter targets"
                    );
                }
            }
        }
    }

    #[test]
    fn find_and_patch_zero_loops_rewrites_matching_site_and_skips_clzerod() {
        let loop_bytes: [u8; 12] = [
            0x0F, 0x01, 0xFC, // clzero
            0x48, 0x83, 0xC0, 0x40, // add rax, 0x40
            0x48, 0x39, 0xD0, // cmp rax, rdx
            0x72, 0xF4, // jb -12
        ];
        let mut buf = vec![0x90u8; 64];
        buf[4] = 0x67; // addr32 prefix -> clzerod (must be skipped)
        buf[5..17].copy_from_slice(&loop_bytes);
        buf[24..36].copy_from_slice(&loop_bytes);

        let at = 0x0000_7FF6_8000_0000usize;
        let thunks = 0x0000_7FF6_8010_0000usize;
        let sites = find_zero_loops(&buf, at);
        assert_eq!(sites, vec![(24, 12, 2)]);

        let count = patch_zero_loop_sites(&mut buf, at, thunks, &sites).unwrap();
        assert_eq!(count, 1);
        assert_eq!(buf[24], 0xE8);
        let expected_rel = (thunks + 2 * ZERO_THUNK_SIZE) as i64 - (at + 24 + 5) as i64;
        assert_eq!(
            &buf[25..29],
            &i32::try_from(expected_rel).unwrap().to_le_bytes()
        );
        assert_eq!(&buf[29..36], &[0x0F, 0x1F, 0x80, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(&buf[5..17], &loop_bytes);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn native_zero_thunk_executes_aligned_and_unaligned_without_veh() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };
        let page = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                8192,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        } as *mut u8;
        assert!(!page.is_null());
        let base = emit_zero_thunks(page, true).unwrap();

        #[repr(C, align(64))]
        struct AlignedBuf([u8; 64 * 7]);
        let mut buf = AlignedBuf([0xA5; 64 * 7]);

        // 1. Aligned fast path (limit = rdx, reg 2): zeroes 5 lines, preserves rdx & r8, sets ZF=1.
        {
            let start = buf.0.as_mut_ptr().wrapping_add(64) as u64;
            let limit = buf.0.as_mut_ptr().wrapping_add(64 * 6) as u64;
            let thunk_addr = base + 2 * ZERO_THUNK_SIZE;
            let (end_rax, out_rdx, out_r8, zf_set): (u64, u64, u64, u8);
            // SAFETY: `thunk_addr` is our executable leaf thunk, `buf` is owned and writable.
            unsafe {
                std::arch::asm!(
                    "call {thunk}",
                    "sete cl",
                    thunk = in(reg) thunk_addr,
                    inout("rax") start => end_rax,
                    inout("rdx") limit => out_rdx,
                    inout("r8") 0x1234_5678_9ABC_DEF0u64 => out_r8,
                    out("cl") zf_set,
                );
            }
            assert_eq!(end_rax, limit);
            assert_eq!(out_rdx, limit);
            assert_eq!(out_r8, 0x1234_5678_9ABC_DEF0);
            assert_eq!(zf_set, 1, "final cmp rax, rdx should set ZF when equal");
            assert!(buf.0[..64].iter().all(|&b| b == 0xA5));
            assert!(buf.0[64..64 * 6].iter().all(|&b| b == 0));
            assert!(buf.0[64 * 6..].iter().all(|&b| b == 0xA5));
        }

        // 2. Unaligned cold path with limit = rcx (reg 1, the scratch reg itself!) AND limit = rdx (reg 2)
        //    and limit = r15 (reg 15): executes 100% natively with ZERO VEH traps!
        let emulated_before = EMULATED.load(Relaxed);
        for &(off, align_limit) in &[(1usize, false), (7, true), (63, false)] {
            // limit = rcx (reg 1)
            buf.0.fill(0x5A);
            let start = buf.0.as_mut_ptr().wrapping_add(64 + off) as u64;
            let limit = if align_limit {
                buf.0.as_mut_ptr().wrapping_add(64 * 4) as u64
            } else {
                buf.0.as_mut_ptr().wrapping_add(64 * 4 + off) as u64
            };
            let thunk_rcx = base + ZERO_THUNK_SIZE;
            let (end_rax, out_rcx, cf_set, zf_set): (u64, u64, u8, u8);
            // SAFETY: executable thunk for limit=rcx; writable buffer.
            unsafe {
                std::arch::asm!(
                    "call {thunk}",
                    "setb dl",
                    "sete r8b",
                    thunk = in(reg) thunk_rcx,
                    inout("rax") start => end_rax,
                    inout("rcx") limit => out_rcx,
                    out("dl") cf_set,
                    out("r8b") zf_set,
                );
            }
            let expected_rax = buf.0.as_mut_ptr().wrapping_add(64 * 4 + off) as u64;
            assert_eq!(end_rax, expected_rax, "rcx off={off} align={align_limit}");
            assert_eq!(out_rcx, limit, "rcx must be preserved");
            assert_eq!(cf_set, 0);
            assert_eq!(zf_set != 0, !align_limit);
            assert!(buf.0[..64].iter().all(|&b| b == 0x5A));
            assert!(buf.0[64..64 * 4].iter().all(|&b| b == 0));
            assert!(buf.0[64 * 4..].iter().all(|&b| b == 0x5A));

            // limit = rdx (reg 2), verifying rcx is preserved across the cold path!
            buf.0.fill(0x5A);
            let thunk_rdx = base + 2 * ZERO_THUNK_SIZE;
            let sentinel_rcx = 0xCAFE_BABE_DEAD_BEEFu64;
            let (end_rax2, out_rcx2, out_rdx2, cf2, zf2): (u64, u64, u64, u8, u8);
            // SAFETY: executable thunk for limit=rdx; writable buffer.
            unsafe {
                std::arch::asm!(
                    "call {thunk}",
                    "setb r8b",
                    "sete r9b",
                    thunk = in(reg) thunk_rdx,
                    inout("rax") start => end_rax2,
                    inout("rcx") sentinel_rcx => out_rcx2,
                    inout("rdx") limit => out_rdx2,
                    out("r8b") cf2,
                    out("r9b") zf2,
                );
            }
            assert_eq!(end_rax2, expected_rax);
            assert_eq!(out_rcx2, sentinel_rcx, "scratch rcx must be preserved");
            assert_eq!(out_rdx2, limit);
            assert_eq!(cf2, 0);
            assert_eq!(zf2 != 0, !align_limit);
            assert!(buf.0[..64].iter().all(|&b| b == 0x5A));
            assert!(buf.0[64..64 * 4].iter().all(|&b| b == 0));
            assert!(buf.0[64 * 4..].iter().all(|&b| b == 0x5A));
        }

        // 3. Single-pass edge case (`start >= limit` on unaligned address): zeroes exactly 1 line.
        buf.0.fill(0x5A);
        let start = buf.0.as_mut_ptr().wrapping_add(64 + 13) as u64;
        let limit = buf.0.as_mut_ptr().wrapping_add(64) as u64;
        let thunk_r8 = base + 8 * ZERO_THUNK_SIZE;
        let (end_rax3, out_r8_3): (u64, u64);
        unsafe {
            std::arch::asm!(
                "call {thunk}",
                thunk = in(reg) thunk_r8,
                inout("rax") start => end_rax3,
                inout("r8") limit => out_r8_3,
            );
        }
        assert_eq!(end_rax3, start + 64);
        assert_eq!(out_r8_3, limit);
        assert!(buf.0[..64].iter().all(|&b| b == 0x5A));
        assert!(buf.0[64..128].iter().all(|&b| b == 0));
        assert!(buf.0[128..].iter().all(|&b| b == 0x5A));

        assert_eq!(
            EMULATED.load(Relaxed),
            emulated_before,
            "native thunks must never trigger VEH emulation"
        );
        // Verify stats counters incremented on page 1 (1 aligned + 7 unaligned).
        let (aligned_hits, unaligned_hits) = unsafe {
            (
                AtomicU64::from_ptr(
                    (base + THUNK_STATS_PAGE_OFFSET + THUNK_ALIGNED_HITS_OFFSET) as *mut u64,
                )
                .load(Relaxed),
                AtomicU64::from_ptr(
                    (base + THUNK_STATS_PAGE_OFFSET + THUNK_UNALIGNED_FALLBACKS_OFFSET) as *mut u64,
                )
                .load(Relaxed),
            )
        };
        assert_eq!(aligned_hits, 1);
        assert_eq!(unaligned_hits, 7);

        // SAFETY: allocated above.
        unsafe { VirtualFree(page as _, 0, MEM_RELEASE) };
    }
}
