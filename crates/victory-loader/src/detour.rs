//! Ported from larp-main (crates/larp-loader/src/detour.rs and replay.rs's
//! `iced-x86` displaced-prologue decoder, GPL-3.0-or-later, Darner / VIscosity
//! lineage).
//!
//! Detours: our code in place of a title function, which stays callable.
//!
//! ```text
//! function:  jmp relay              ; E9 rel32, over its first instructions
//! relay:     jmp [rip+0]; <hook>    ; FF 25 00000000, imm64
//! original:  <the instructions the jump displaced>
//!            jmp [rip+0]; <function + their length>
//! ```
//!
//! The relay and the copy lie in a page of ours within reach of a 32-bit
//! jump of the function (as the TLS thunks do, `crate::tls::near`); the hook
//! may lie anywhere. Calling `original` runs the function as it was: no
//! register is touched on either way, and from the end of the displaced
//! instructions on the function's frame and unwind data are its own (a
//! stack walk from inside it passes through the hook's frame to the
//! title's caller). The copy itself has no unwind data: a walk of a thread
//! caught in those few instructions reads it as a leaf.
//!
//! Instruction boundaries and RIP-relative displacements are checked with
//! `iced-x86`: [`detour`] verifies that caller-supplied `displaced` bytes are
//! whole 64-bit instructions with no un-relocated RIP-relative operands or
//! relative branches, and [`decode_displaced`] / [`detour_found`] decode a
//! function's opening instructions automatically without hand-maintained byte
//! slices.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use iced_x86::{Decoder, DecoderError, DecoderOptions, FlowControl};
use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, VirtualProtect};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// `jmp [rip+0]`, followed by the address.
const JUMP: [u8; 6] = [0xFF, 0x25, 0, 0, 0, 0];
const JUMP_LEN: usize = JUMP.len() + 8;
/// The most bytes a detour displaces: a five-byte jump can end inside an
/// instruction of up to fifteen.
const MAX_DISPLACED: usize = 19;
/// One detour's room in a page: the relay, the copy and the jump back.
const SLOT: usize = (JUMP_LEN + MAX_DISPLACED + JUMP_LEN).next_multiple_of(16);
const PAGE: usize = 0x1000;
/// How far from a function a page of an earlier detour may lie to serve it
/// too. A new page lies within 1 GiB (`crate::tls::near`), and a 32-bit
/// displacement reaches 2 GiB: the rest is for what the displaced
/// instructions address, elsewhere in the function's image.
const REACH: usize = 0x6000_0000;

/// Our pages and how much of each is used.
static PAGES: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

#[derive(Debug, thiserror::Error)]
pub enum DetourError {
    #[error("a detour displaces 5 to {MAX_DISPLACED} bytes and a patch as many as it replaces, not {0}")]
    Length(usize),
    #[error("a displacement at {0} is not inside the displaced bytes")]
    Displacement(usize),
    #[error("the bytes at {0:#x} do not end on a safe instruction boundary")]
    Boundary(usize),
    #[error("the code at {0:#x} is not the code the hook was written for")]
    OtherCode(usize),
    #[error("no free page near {0:#x}")]
    NoRoom(usize),
    #[error("{0:#x} is out of reach of a 32-bit displacement")]
    Reach(usize),
    #[error("the code at {0:#x} cannot be made writable")]
    Protect(usize),
}

/// Decodes whole 64-bit instructions at the start of `code` (at virtual
/// address `ip`) until at least 5 bytes are covered, returning `(len,
/// relative_offsets)` where `relative_offsets` lists the byte offsets of
/// 32-bit RIP-relative memory displacements and direct `call rel32` targets
/// inside `code[..len]`.
///
/// Returns `None` if:
/// - `code` has fewer than 5 bytes, or the displaced prefix exceeds
///   `MAX_DISPLACED` bytes;
/// - any displaced instruction is invalid, truncated, or is a branch / non-`E8`
///   control-flow transfer;
/// - a RIP-relative memory operand does not have a 4-byte displacement; or
/// - any branch later in `code` targets inside `(ip, ip + len)`.
pub fn decode_displaced(code: &[u8], ip: u64) -> Option<(usize, Vec<usize>)> {
    if code.len() < 5 {
        return None;
    }
    let mut decoder = Decoder::with_ip(64, code, ip, DecoderOptions::NONE);
    let mut len = 0usize;
    let mut relative = Vec::new();
    while len < 5 {
        if !decoder.can_decode() {
            return None;
        }
        let ins = decoder.decode();
        if ins.is_invalid() || decoder.last_error() != DecoderError::None {
            return None;
        }
        let offsets = decoder.get_constant_offsets(&ins);
        match ins.flow_control() {
            FlowControl::Next => {
                if ins.is_ip_rel_memory_operand() {
                    if offsets.displacement_size() != 4 {
                        return None;
                    }
                    relative.push(len + offsets.displacement_offset());
                }
            }
            // `call rel32`: its field is aimed like a RIP-relative one.
            FlowControl::Call if ins.len() == 5 && code[len] == 0xE8 => {
                relative.push(len + 1);
            }
            _ => return None,
        }
        len += ins.len();
    }
    if len > MAX_DISPLACED {
        return None;
    }
    // Check whether any intra-function branch later in `code` lands inside the
    // bytes we would overwrite with `jmp rel32` + `0xCC` padding.
    while decoder.can_decode() {
        let ins = decoder.decode();
        if ins.is_invalid() || decoder.last_error() != DecoderError::None {
            break;
        }
        if matches!(
            ins.flow_control(),
            FlowControl::ConditionalBranch | FlowControl::UnconditionalBranch
        ) {
            let to = ins.near_branch_target();
            if to > ip && to < ip.wrapping_add(len as u64) {
                return None;
            }
        }
    }
    Some((len, relative))
}

/// Verifies with `iced-x86` that `displaced` consists of whole valid 64-bit
/// instructions that can be relocated to a trampoline, and that every
/// RIP-relative operand or direct `call rel32` inside `displaced` is listed in
/// `rip_relative`.
fn validate_displaced_boundaries(
    target: usize,
    displaced: &[u8],
    rip_relative: &[usize],
) -> Result<(), DetourError> {
    let mut decoder = Decoder::with_ip(64, displaced, target as u64, DecoderOptions::NONE);
    let mut consumed = 0usize;
    while decoder.can_decode() {
        let ins = decoder.decode();
        if ins.is_invalid() || decoder.last_error() != DecoderError::None {
            return Err(DetourError::Boundary(target));
        }
        let offsets = decoder.get_constant_offsets(&ins);
        match ins.flow_control() {
            FlowControl::Next => {
                if ins.is_ip_rel_memory_operand()
                    && (offsets.displacement_size() != 4
                        || !rip_relative.contains(&(consumed + offsets.displacement_offset())))
                {
                    return Err(DetourError::Boundary(target));
                }
            }
            FlowControl::Call if ins.len() == 5 && displaced[consumed] == 0xE8 => {
                if !rip_relative.contains(&(consumed + 1)) {
                    return Err(DetourError::Boundary(target));
                }
            }
            _ => return Err(DetourError::Boundary(target)),
        }
        consumed += ins.len();
    }
    if consumed != displaced.len() {
        return Err(DetourError::Boundary(target));
    }
    Ok(())
}

/// Verifies with `iced-x86` that `entry` consists of whole valid 64-bit
/// instructions (branches and calls permitted, since [`replace`] never runs
/// the overwritten bytes again).
fn validate_whole_instructions(target: usize, entry: &[u8]) -> Result<(), DetourError> {
    let mut decoder = Decoder::with_ip(64, entry, target as u64, DecoderOptions::NONE);
    let mut consumed = 0usize;
    while decoder.can_decode() {
        let ins = decoder.decode();
        if ins.is_invalid() || decoder.last_error() != DecoderError::None {
            return Err(DetourError::Boundary(target));
        }
        consumed += ins.len();
    }
    if consumed != entry.len() {
        return Err(DetourError::Boundary(target));
    }
    Ok(())
}

/// Puts `hook` in place of the function at `target`, whose first bytes are
/// `displaced`, and stores in `original` what to call for the function as
/// it was (same signature), before the first call can reach the hook.
/// `rip_relative` holds the offsets in `displaced` of the 32-bit
/// displacements of RIP-relative operands (or direct `call rel32` targets).
/// On an error the function is as it was.
///
/// # Safety
/// `target` is the start of a function in mapped code whose first
/// `displaced.len()` bytes are whole instructions that no branch targets and
/// that hold no relative branch; `hook` has the function's signature and
/// lives as long as the process; no thread is executing those bytes (the
/// write over them is not atomic: detours go in before the title runs).
pub unsafe fn detour(
    target: usize,
    displaced: &[u8],
    rip_relative: &[usize],
    hook: usize,
    original: &AtomicUsize,
) -> Result<(), DetourError> {
    // SAFETY: forwarded from `detour`'s safety contract.
    unsafe { detour_in(&PAGES, target, displaced, rip_relative, hook, original) }
}

/// [`detour`] with the displaced instructions discovered automatically by
/// decoding `[target, end)` via `iced-x86`: refused if its first five bytes
/// hold a branch or are branched into.
///
/// # Safety
/// As [`detour`]; `[target, end)` is a whole function of mapped code.
pub unsafe fn detour_found(
    target: usize,
    end: usize,
    hook: usize,
    original: &AtomicUsize,
) -> Result<(), DetourError> {
    if end <= target {
        return Err(DetourError::Length(0));
    }
    // SAFETY: `[target, end)` is mapped code by contract.
    let code = unsafe { std::slice::from_raw_parts(target as *const u8, end - target) };
    let Some((len, relative)) = decode_displaced(code, target as u64) else {
        return Err(DetourError::Boundary(target));
    };
    // SAFETY: forwarded from `detour_found`'s safety contract; `len` and
    // `relative` were verified by `decode_displaced`.
    unsafe { detour(target, &code[..len], &relative, hook, original) }
}

unsafe fn detour_in(
    pages_pool: &Mutex<Vec<(usize, usize)>>,
    target: usize,
    displaced: &[u8],
    rip_relative: &[usize],
    hook: usize,
    original: &AtomicUsize,
) -> Result<(), DetourError> {
    let len = displaced.len();
    if !(5..=MAX_DISPLACED).contains(&len) {
        return Err(DetourError::Length(len));
    }
    if let Some(&at) = rip_relative.iter().find(|&&at| at + 4 > len) {
        return Err(DetourError::Displacement(at));
    }
    validate_displaced_boundaries(target, displaced, rip_relative)?;
    // SAFETY: mapped code, by contract.
    if unsafe { std::slice::from_raw_parts(target as *const u8, len) } != displaced {
        return Err(DetourError::OtherCode(target));
    }
    let mut pages = pages_pool.lock().unwrap_or_else(|e| e.into_inner());
    let serves =
        |&(page, used): &(usize, usize)| page.abs_diff(target) <= REACH && used + SLOT <= PAGE;
    let index = match pages.iter().position(serves) {
        Some(index) => index,
        None => {
            let page = crate::tls::near(target, 0).map_err(|_| DetourError::NoRoom(target))?;
            pages.push((page as usize, 0));
            pages.len() - 1
        }
    };
    let (page, used) = pages[index];
    let relay = page + used;
    let copy = relay + JUMP_LEN;

    let mut code = Vec::with_capacity(SLOT);
    code.extend_from_slice(&JUMP);
    code.extend_from_slice(&(hook as u64).to_le_bytes());
    code.extend_from_slice(displaced);
    for &at in rip_relative {
        // The operand is where it was; the instruction is not.
        let field = JUMP_LEN + at;
        let old = i32::from_le_bytes(code[field..field + 4].try_into().expect("four bytes"));
        let aimed = (target + at + 4).wrapping_add_signed(old as isize);
        let new = i32::try_from(aimed as i64 - (copy + at + 4) as i64)
            .map_err(|_| DetourError::Reach(aimed))?;
        code[field..field + 4].copy_from_slice(&new.to_le_bytes());
    }
    code.extend_from_slice(&JUMP);
    code.extend_from_slice(&((target + len) as u64).to_le_bytes());
    let jump = i32::try_from(relay as i64 - (target + 5) as i64)
        .map_err(|_| DetourError::Reach(relay))?;

    // SAFETY: our page, executable whenever a detour in it can run (other
    // slots of it may be running now); then the function's first bytes, by
    // contract, made writable for the jump and given their protection back.
    unsafe {
        let mut target_old = 0u32;
        if VirtualProtect(target as *const _, len, PAGE_EXECUTE_READWRITE, &mut target_old) == 0 {
            return Err(DetourError::Protect(target));
        }
        let mut page_old = 0u32;
        if VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READWRITE, &mut page_old) == 0 {
            VirtualProtect(target as *const _, len, target_old, &mut target_old);
            return Err(DetourError::Protect(page));
        }
        std::ptr::copy_nonoverlapping(code.as_ptr(), relay as *mut u8, code.len());
        VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READ, &mut page_old);
        FlushInstructionCache(GetCurrentProcess(), relay as *const _, code.len());

        // Commit the relay slot and publish `original` only after both
        // `VirtualProtect` calls succeed, and before patching `target`.
        pages[index].1 = used + SLOT;
        original.store(copy, Ordering::Release);

        let entry = std::slice::from_raw_parts_mut(target as *mut u8, len);
        // The jump, and traps over what is left of the last instruction.
        entry[0] = 0xE9;
        entry[1..5].copy_from_slice(&jump.to_le_bytes());
        entry[5..].fill(0xCC);
        VirtualProtect(target as *const _, len, target_old, &mut target_old);
        FlushInstructionCache(GetCurrentProcess(), target as *const _, len);
    }
    tracing::trace!(
        target = format_args!("{target:#x}"),
        relay = format_args!("{relay:#x}"),
        hook = format_args!("{hook:#x}"),
        "detour: placed"
    );
    Ok(())
}

/// The 32-bit displacement that takes a five-byte jump or call at `target`
/// to `hook`: to the hook itself where it is in reach, else to a relay
/// (`jmp [rip+0]; <hook>`) in a page of ours near `target`.
fn reach(target: usize, hook: usize) -> Result<i32, DetourError> {
    let aim = |to: usize| i32::try_from(to as i64 - (target + 5) as i64).ok();
    if let Some(jump) = aim(hook) {
        return Ok(jump);
    }
    let mut pages = PAGES.lock().unwrap_or_else(|e| e.into_inner());
    let serves =
        |&(page, used): &(usize, usize)| page.abs_diff(target) <= REACH && used + SLOT <= PAGE;
    let index = match pages.iter().position(serves) {
        Some(index) => index,
        None => {
            let page = crate::tls::near(target, 0).map_err(|_| DetourError::NoRoom(target))?;
            pages.push((page as usize, 0));
            pages.len() - 1
        }
    };
    let (page, used) = pages[index];
    let relay = page + used;
    let jump = aim(relay).ok_or(DetourError::Reach(relay))?;
    let mut code = Vec::with_capacity(JUMP_LEN);
    code.extend_from_slice(&JUMP);
    code.extend_from_slice(&(hook as u64).to_le_bytes());
    // SAFETY: our page, executable whenever a detour in it can run.
    unsafe {
        let mut old = 0u32;
        if VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return Err(DetourError::Protect(page));
        }
        std::ptr::copy_nonoverlapping(code.as_ptr(), relay as *mut u8, code.len());
        VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READ, &mut old);
        FlushInstructionCache(GetCurrentProcess(), relay as *const _, code.len());
    }
    pages[index].1 = used + SLOT;
    Ok(jump)
}

/// Puts `hook` in place of the function at `target` for good: the
/// function's entry jumps to the hook (directly, or through a relay in a
/// page of ours when the hook is out of a 32-bit jump's reach) and nothing
/// that can run the function as it was is kept. `entry` names the
/// function's first bytes, compared with the image before anything is
/// written, so another build is refused and not broken. On an error the
/// function is as it was.
///
/// The bytes the jump covers are never run again, so unlike [`detour`]'s
/// they may hold a relative call or branch, or a RIP-relative operand. What
/// is still required: `entry` is whole instructions of five bytes or more
/// (the jump's five, with traps over the rest of the last), no thread is
/// inside them while they are written, and the function is at least as long
/// as the jump.
///
/// # Safety
/// `target` is the start of a function in mapped code, at least five bytes
/// long, whose first bytes are `entry`; `hook` has the function's signature
/// and does all the function did that its callers rely on, and lives as long
/// as the process; no thread is executing those bytes (replacements go in
/// before the title runs).
pub unsafe fn replace(target: usize, entry: &[u8], hook: usize) -> Result<(), DetourError> {
    let len = entry.len();
    if !(5..=MAX_DISPLACED).contains(&len) {
        return Err(DetourError::Length(len));
    }
    validate_whole_instructions(target, entry)?;
    // SAFETY: mapped code, by contract.
    if unsafe { std::slice::from_raw_parts(target as *const u8, len) } != entry {
        return Err(DetourError::OtherCode(target));
    }
    let jump = reach(target, hook)?;
    // SAFETY: the function's first bytes, by contract, made writable for the
    // jump and given their protection back.
    unsafe {
        let mut old = 0u32;
        if VirtualProtect(target as *const _, len, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return Err(DetourError::Protect(target));
        }
        let bytes = std::slice::from_raw_parts_mut(target as *mut u8, len);
        bytes[0] = 0xE9;
        bytes[1..5].copy_from_slice(&jump.to_le_bytes());
        bytes[5..].fill(0xCC);
        VirtualProtect(target as *const _, len, old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), target as *const _, len);
    }
    tracing::trace!(
        target = format_args!("{target:#x}"),
        hook = format_args!("{hook:#x}"),
        "replacement: placed"
    );
    Ok(())
}

/// Makes the call at `target` (the five bytes `old`: `E8` and a 32-bit
/// displacement) call `hook` in place of the function it named; the
/// arguments and the return are the instruction's own, so `hook` has the
/// signature of the function it stands in for at this one site. On an error
/// the code is as it was.
///
/// # Safety
/// `target` is a direct call in mapped code whose bytes are `old`; `hook`
/// may be called there and lives as long as the process; no thread is
/// executing those bytes (they go in before the title runs).
pub unsafe fn call_site(target: usize, old: &[u8; 5], hook: usize) -> Result<(), DetourError> {
    if old[0] != 0xE8 {
        return Err(DetourError::OtherCode(target));
    }
    // SAFETY: mapped code, by contract.
    if unsafe { std::slice::from_raw_parts(target as *const u8, 5) } != old {
        return Err(DetourError::OtherCode(target));
    }
    let to = reach(target, hook)?;
    let mut new = [0xE8u8; 5];
    new[1..].copy_from_slice(&to.to_le_bytes());
    // SAFETY: as this function's contract.
    unsafe { patch(target, old, &new) }
}

/// `len` zeroed, writable bytes of ours that a 32-bit displacement in code
/// near `target` reaches, for a table of the title's moved out of its
/// image ([`patch`] then aims the instructions that address it). Never
/// freed.
pub fn near_data(target: usize, len: usize) -> Result<usize, DetourError> {
    crate::tls::near_block(target, 0, len)
        .map(|p| p as usize)
        .map_err(|_| DetourError::NoRoom(target))
}

/// Writes `new` over the bytes `old` of title code at `target` (whole
/// instructions of the same length). On an error the code is as it was.
///
/// # Safety
/// `target` is mapped code whose bytes `old` are whole instructions, and
/// `new` is code that may stand there; no thread is executing those bytes
/// (patches go in before the title runs).
pub unsafe fn patch(target: usize, old: &[u8], new: &[u8]) -> Result<(), DetourError> {
    let len = old.len();
    if len == 0 || new.len() != len {
        return Err(DetourError::Length(new.len()));
    }
    // SAFETY: mapped code, by contract; made writable for the write and
    // given its protection back.
    unsafe {
        if std::slice::from_raw_parts(target as *const u8, len) != old {
            return Err(DetourError::OtherCode(target));
        }
        let mut before = 0u32;
        if VirtualProtect(target as *const _, len, PAGE_EXECUTE_READWRITE, &mut before) == 0 {
            return Err(DetourError::Protect(target));
        }
        std::ptr::copy_nonoverlapping(new.as_ptr(), target as *mut u8, len);
        VirtualProtect(target as *const _, len, before, &mut before);
        FlushInstructionCache(GetCurrentProcess(), target as *const _, len);
    }
    Ok(())
}

/// Puts `stub` (position-independent code that ends in `ret` and leaves
/// every register the title's code at `target` still needs) in a page of
/// ours near `target` and writes a call to it over the instructions `old`
/// there (whole instructions, five bytes or more; what is left of them
/// becomes no-ops). The stub does what `old` did, and more. On an error the
/// code is as it was.
///
/// # Safety
/// `target` is mapped code whose bytes `old` are whole instructions that no
/// branch enters but at their first; `stub` may run in their place; no
/// thread is executing those bytes (stubs go in before the title runs).
pub unsafe fn call_stub(target: usize, old: &[u8], stub: &[u8]) -> Result<(), DetourError> {
    if !(5..=MAX_DISPLACED).contains(&old.len()) {
        return Err(DetourError::Length(old.len()));
    }
    if stub.len() > SLOT {
        return Err(DetourError::Length(stub.len()));
    }
    let at = {
        let mut pages = PAGES.lock().unwrap_or_else(|e| e.into_inner());
        let serves =
            |&(page, used): &(usize, usize)| page.abs_diff(target) <= REACH && used + SLOT <= PAGE;
        let index = match pages.iter().position(serves) {
            Some(index) => index,
            None => {
                let page = crate::tls::near(target, 0).map_err(|_| DetourError::NoRoom(target))?;
                pages.push((page as usize, 0));
                pages.len() - 1
            }
        };
        let (page, used) = pages[index];
        // SAFETY: our page, executable whenever code in it can run.
        unsafe {
            let mut was = 0u32;
            if VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READWRITE, &mut was) == 0 {
                return Err(DetourError::Protect(page));
            }
            std::ptr::copy_nonoverlapping(stub.as_ptr(), (page + used) as *mut u8, stub.len());
            VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READ, &mut was);
            FlushInstructionCache(GetCurrentProcess(), (page + used) as *const _, stub.len());
        }
        pages[index].1 = used + SLOT;
        page + used
    };
    let to = i32::try_from(at as i64 - (target + 5) as i64).map_err(|_| DetourError::Reach(at))?;
    let mut new = vec![0x90u8; old.len()];
    new[0] = 0xE8;
    new[1..5].copy_from_slice(&to.to_le_bytes());
    // SAFETY: as this function's contract.
    unsafe { patch(target, old, &new) }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE,
        MapViewOfFile, PAGE_READWRITE, UnmapViewOfFile, VirtualAlloc, VirtualFree,
    };

    #[test]
    fn detour_failed_target_protect_leaves_original_and_pages_unchanged() {
        extern "system" fn dummy_hook() {}

        // Create a pagefile-backed section, write a 5-byte stub via a writable
        // view, then map a read-only view so reading `displaced` succeeds while
        // `VirtualProtect(..., PAGE_EXECUTE_READWRITE)` fails deterministically.
        let stub = [0x90u8; 5];
        // SAFETY: Win32 section creation, view mapping, and cleanup.
        unsafe {
            let mapping = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                std::ptr::null(),
                PAGE_READWRITE,
                0,
                PAGE as u32,
                std::ptr::null(),
            );
            assert!(!mapping.is_null());

            let rw = MapViewOfFile(mapping, FILE_MAP_WRITE, 0, 0, PAGE);
            assert!(!rw.Value.is_null());
            std::ptr::copy_nonoverlapping(stub.as_ptr(), rw.Value.cast::<u8>(), stub.len());
            assert_ne!(UnmapViewOfFile(rw), 0);

            let ro = MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, PAGE);
            assert!(!ro.Value.is_null());

            let target = ro.Value as usize;
            let original = AtomicUsize::new(0);
            // Use a test-local pool so parallel tests mutating global `PAGES`
            // can never race with our slot-usage assertions.
            let local_pages: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

            let err = detour_in(
                &local_pages,
                target,
                &stub,
                &[],
                dummy_hook as *const () as usize,
                &original,
            )
            .expect_err("VirtualProtect(PAGE_EXECUTE_READWRITE) must fail on FILE_MAP_READ view");
            assert!(
                matches!(err, DetourError::Protect(addr) if addr == target),
                "unexpected error: {err:?}"
            );
            assert_eq!(
                original.load(Ordering::Acquire),
                0,
                "original must not be mutated when VirtualProtect(target) fails"
            );
            let used_after: usize = local_pages
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(|&(_, used)| used)
                .sum();
            assert_eq!(
                used_after, 0,
                "relay slot must not be consumed when VirtualProtect(target) fails"
            );

            for (page, _) in local_pages.into_inner().unwrap_or_else(|e| e.into_inner()) {
                assert_ne!(VirtualFree(page as *mut _, 0, MEM_RELEASE), 0);
            }
            assert_ne!(UnmapViewOfFile(ro), 0);
            assert_ne!(CloseHandle(mapping), 0);
        }
    }

    #[test]
    fn detour_relocates_rip_relative_instruction_and_runs_original_trampoline() {
        static ORIG: AtomicUsize = AtomicUsize::new(0);
        extern "system" fn hook(x: u32) -> u32 {
            // SAFETY: `ORIG` holds the trampoline matching `extern "system" fn(u32) -> u32`.
            let orig: extern "system" fn(u32) -> u32 =
                unsafe { std::mem::transmute(ORIG.load(Ordering::Acquire)) };
            orig(x) + 100
        }

        // Code layout in a freshly allocated executable page:
        //   0x00: 8b 05 0a 00 00 00   mov eax, dword ptr [rip + 10]  (targets 0x10)
        //   0x06: 01 c8               add eax, ecx
        //   0x08: c3                  ret
        //   0x10: 2a 00 00 00         u32 = 42
        let displaced = [0x8b, 0x05, 0x0a, 0x00, 0x00, 0x00];
        let mut page_bytes = [0u8; 20];
        page_bytes[0..6].copy_from_slice(&displaced);
        page_bytes[6..9].copy_from_slice(&[0x01, 0xc8, 0xc3]);
        page_bytes[16..20].copy_from_slice(&42u32.to_le_bytes());

        // SAFETY: allocate private executable page, verify baseline call, detour, and free.
        unsafe {
            let mem = VirtualAlloc(
                std::ptr::null(),
                PAGE,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            );
            assert!(!mem.is_null());
            std::ptr::copy_nonoverlapping(page_bytes.as_ptr(), mem.cast::<u8>(), page_bytes.len());
            let mut old = 0u32;
            assert_ne!(VirtualProtect(mem, PAGE, PAGE_EXECUTE_READ, &mut old), 0);
            FlushInstructionCache(GetCurrentProcess(), mem, page_bytes.len());

            let func: extern "system" fn(u32) -> u32 = std::mem::transmute(mem);
            assert_eq!(func(5), 47);

            ORIG.store(0, Ordering::Release);
            detour(
                mem as usize,
                &displaced,
                &[2],
                hook as *const () as usize,
                &ORIG,
            )
            .expect("detour must succeed on executable page");
            assert_ne!(ORIG.load(Ordering::Acquire), 0);
            assert_eq!(func(5), 147);

            assert_ne!(VirtualFree(mem, 0, MEM_RELEASE), 0);
        }
    }

    #[test]
    fn detour_refuses_prologue_mismatch_and_partial_instruction_boundaries() {
        extern "system" fn dummy_hook() {}
        let original = AtomicUsize::new(0);
        let code = [0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x20, 0xC3];
        let target = code.as_ptr() as usize;

        // Mismatched prologue bytes -> OtherCode, original untouched.
        let wrong = [0x55, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x20];
        // SAFETY: `code` is readable and we expect refusal before any write.
        let err = unsafe { detour(target, &wrong, &[], dummy_hook as *const () as usize, &original) }
            .unwrap_err();
        assert!(matches!(err, DetourError::OtherCode(addr) if addr == target));
        assert_eq!(original.load(Ordering::Acquire), 0);

        // Split 6-byte `mov eax, [rip + 10]` at 5 bytes -> Boundary error.
        let split = [0x8b, 0x05, 0x0a, 0x00, 0x00];
        // SAFETY: validated before dereferencing `target`.
        let err = unsafe { detour(target, &split, &[], dummy_hook as *const () as usize, &original) }
            .unwrap_err();
        assert!(matches!(err, DetourError::Boundary(addr) if addr == target));

        // Un-relocated RIP-relative operand -> Boundary error.
        let rip_insn = [0x8b, 0x05, 0x0a, 0x00, 0x00, 0x00];
        // SAFETY: validated before dereferencing `target`.
        let err =
            unsafe { detour(target, &rip_insn, &[], dummy_hook as *const () as usize, &original) }
                .unwrap_err();
        assert!(matches!(err, DetourError::Boundary(addr) if addr == target));
    }

    #[test]
    fn decode_displaced_finds_instruction_boundaries_and_rejects_interior_branches() {
        // `mov eax, [rip + 10]; add eax, ecx; ret` -> 6 bytes, reloc at offset 2.
        let code = [0x8b, 0x05, 0x0a, 0x00, 0x00, 0x00, 0x01, 0xc8, 0xc3];
        assert_eq!(decode_displaced(&code, 0x1_4000_0000), Some((6, vec![2])));

        // Branch inside the opening 5 bytes -> refused.
        let short_jmp = [0xEB, 0x03, 0x90, 0x90, 0x90, 0xC3];
        assert_eq!(decode_displaced(&short_jmp, 0x1_4000_0000), None);

        // Backward branch landing at byte +1 (inside displaced 5-byte prefix) -> refused.
        // 0: 90 (nop), 1: 90 (nop), 2: 90, 3: 90, 4: 90, 5: EB FA (jmp -6 -> offset 1)
        let interior_target = [0x90, 0x90, 0x90, 0x90, 0x90, 0xEB, 0xFA, 0xC3];
        assert_eq!(decode_displaced(&interior_target, 0x1_4000_0000), None);

        // Backward branch landing at byte +0 (function entry itself) -> allowed.
        // 5: EB F9 (jmp -7 -> offset 0)
        let entry_target = [0x90, 0x90, 0x90, 0x90, 0x90, 0xEB, 0xF9, 0xC3];
        assert_eq!(decode_displaced(&entry_target, 0x1_4000_0000), Some((5, vec![])));
    }

    #[test]
    fn detour_found_automatically_decodes_and_relocates_prologue() {
        static ORIG: AtomicUsize = AtomicUsize::new(0);
        extern "system" fn hook(x: u32) -> u32 {
            // SAFETY: `ORIG` holds the trampoline matching `extern "system" fn(u32) -> u32`.
            let orig: extern "system" fn(u32) -> u32 =
                unsafe { std::mem::transmute(ORIG.load(Ordering::Acquire)) };
            orig(x) * 2
        }

        // 0x00: 8b 05 0a 00 00 00   mov eax, dword ptr [rip + 10] (targets 0x10)
        // 0x06: 01 c8               add eax, ecx
        // 0x08: c3                  ret
        // 0x10: 07 00 00 00         u32 = 7
        let mut page_bytes = [0u8; 20];
        page_bytes[0..6].copy_from_slice(&[0x8b, 0x05, 0x0a, 0x00, 0x00, 0x00]);
        page_bytes[6..9].copy_from_slice(&[0x01, 0xc8, 0xc3]);
        page_bytes[16..20].copy_from_slice(&7u32.to_le_bytes());

        // SAFETY: private executable page allocated, exercised, and freed.
        unsafe {
            let mem = VirtualAlloc(
                std::ptr::null(),
                PAGE,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            );
            assert!(!mem.is_null());
            std::ptr::copy_nonoverlapping(page_bytes.as_ptr(), mem.cast::<u8>(), page_bytes.len());
            let mut old = 0u32;
            assert_ne!(VirtualProtect(mem, PAGE, PAGE_EXECUTE_READ, &mut old), 0);
            FlushInstructionCache(GetCurrentProcess(), mem, page_bytes.len());

            let func: extern "system" fn(u32) -> u32 = std::mem::transmute(mem);
            assert_eq!(func(3), 10);

            ORIG.store(0, Ordering::Release);
            detour_found(
                mem as usize,
                mem as usize + 9,
                hook as *const () as usize,
                &ORIG,
            )
            .expect("detour_found must decode and relocate the RIP-relative prologue");
            assert_eq!(func(3), 20);

            assert_ne!(VirtualFree(mem, 0, MEM_RELEASE), 0);
        }
    }
}
