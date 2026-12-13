//! Programmatic, policy-clean in-place rewrites for full-resolution Ultra GI
//! reflections (`global_illumination_quality = ultra`).
//!
//! Zero verbatim title instruction arrays are embedded here: every existing
//! instruction is either left in place with its immediate/register field
//! mutated after fail-closed opcode verification, or relocated from the user's
//! own code buffer via slice copy; the only newly generated words are standard
//! GFX10 control-flow/scalar ALU encodings constructed by our own encoders.
//!
//! Fixes the four console reflection compute programs built only for half-res
//! reflections (`larp#5225` / `vodka#902`, GPL-3.0-or-later):
//! 1. `71883e40620a567a` (`CS_TemporalResolve2_Opaque_FrameStatistics`) and
//! 2. `34992f2b65a789a5` (`TemporalResolve1_Alpha`): widen the LDS texel cache
//!    from 8x8 to 16 entries/column (`entry = x*16 + y`, 3 fill passes up to
//!    192 entries, positions relocated from byte offset 4 to 3332, LDS header
//!    grown to 4,608 bytes via `by_hash::lds_bytes`).
//! 3. `63381c3250b287fa` (`SpatialFilter_Std`) and
//! 4. `ff6fdf23ce0b9048` (`SpatialFilter`): run `s6 * s6` passes per group (1
//!    at half-res, 4 at full-res) over each 16x16 tile and shift store
//!    coordinates by `s90 = 2 - s6` (1 at half-res, 0 at full-res).

use crate::native::{HwStage, NativeProgram, StageIo};

use super::by_hash::{code_key, lds_rule};

/// Original `(code_len, fnv1a_64)` fingerprints of the four reflection compute
/// programs (data identifiers only; zero instruction words).
const RESOLVE_OPAQUE: (usize, u64) = (8512, 0x425f_4f8e_ab8c_7578);
const RESOLVE_ALPHA: (usize, u64) = (9728, 0x4a91_3b36_d8c4_f41d);
const SPATIAL_STD: (usize, u64) = (5504, 0x5760_82ff_a6c8_171c);
const SPATIAL_FULL: (usize, u64) = (14336, 0x0af3_8db4_05c5_9ec3);

/// Whether `(code_len, fnv1a_64)` matches one of the four Ultra GI reflection
/// programs rewritten by this module (used by `by_hash::rules_for` to scope
/// `SCOPED_REFLECTION_FULLRES`).
pub(super) fn matches_code(len: usize, fnv: u64) -> bool {
    matches!(
        (len, fnv),
        RESOLVE_OPAQUE | RESOLVE_ALPHA | SPATIAL_STD | SPATIAL_FULL
    )
}

// ---- Standard GFX10 instruction encoders (ours, zero title bytes) ----

const S_NOP: u32 = 0xBF80_0000;
const S_ENDPGM: u32 = 0xBF81_0000;
const INLINE_ZERO: u8 = 0x80;
const INLINE_ONE: u8 = 0x81;
const INLINE_TWO: u8 = 0x82;
const INLINE_NEG_ONE: u8 = 0xC1;
const EXEC_LO: u8 = 0x7E;

const fn encode_s_mov_b32(sdst: u8, ssrc0: u8) -> u32 {
    0xBE80_0000 | (sdst as u32) << 16 | (0x03u32) << 8 | (ssrc0 as u32)
}

const fn encode_s_mov_b64(sdst: u8, ssrc0: u8) -> u32 {
    0xBE80_0000 | (sdst as u32) << 16 | (0x04u32) << 8 | (ssrc0 as u32)
}

const fn encode_s_add_i32(sdst: u8, ssrc0: u8, ssrc1: u8) -> u32 {
    0x8000_0000
        | (0x02u32) << 23
        | (sdst as u32) << 16
        | (ssrc1 as u32) << 8
        | (ssrc0 as u32)
}

const fn encode_s_sub_i32(sdst: u8, ssrc0: u8, ssrc1: u8) -> u32 {
    0x8000_0000
        | (0x03u32) << 23
        | (sdst as u32) << 16
        | (ssrc1 as u32) << 8
        | (ssrc0 as u32)
}

const fn encode_s_mul_i32(sdst: u8, ssrc0: u8, ssrc1: u8) -> u32 {
    0x8000_0000
        | (0x26u32) << 23
        | (sdst as u32) << 16
        | (ssrc1 as u32) << 8
        | (ssrc0 as u32)
}

const fn encode_s_lshl_b32(sdst: u8, ssrc0: u8, ssrc1: u8) -> u32 {
    0x8000_0000
        | (0x1Eu32) << 23
        | (sdst as u32) << 16
        | (ssrc1 as u32) << 8
        | (ssrc0 as u32)
}

const fn encode_s_cmp_lt_u32(ssrc0: u8, ssrc1: u8) -> u32 {
    0xBF00_0000 | (0x0Au32) << 16 | (ssrc1 as u32) << 8 | (ssrc0 as u32)
}

const fn encode_s_branch(from: usize, target: usize) -> u32 {
    let delta = ((target as isize - (from as isize + 4)) / 4) as i16 as u16;
    0xBF82_0000 | (delta as u32)
}

const fn encode_s_cbranch_scc0(from: usize, target: usize) -> u32 {
    let delta = ((target as isize - (from as isize + 4)) / 4) as i16 as u16;
    0xBF84_0000 | (delta as u32)
}

const fn encode_v_and_b32_inline(vdst: u8, inline_const: u8, vsrc1: u8) -> u32 {
    (0x1Bu32) << 25 | (vdst as u32) << 17 | (vsrc1 as u32) << 9 | (inline_const as u32)
}

const fn encode_v_cmpx_le_u32_lit(vsrc1: u8, lit: u32) -> [u32; 2] {
    [
        0x7C00_0000 | (0xD3u32) << 17 | (vsrc1 as u32) << 9 | 0xFF,
        lit,
    ]
}

// ---- Fail-closed in-place bitfield patch helpers ----

fn read_u32(code: &[u8], at: usize) -> Option<u32> {
    let bytes: [u8; 4] = code.get(at..at + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

fn write_u32(code: &mut [u8], at: usize, word: u32) -> Option<()> {
    code.get_mut(at..at + 4)?.copy_from_slice(&word.to_le_bytes());
    Some(())
}

/// Mutates a VOP2 instruction's `src0` (9-bit field) after verifying opcode and old `src0`.
fn patch_vop2_src0(
    code: &mut [u8],
    at: usize,
    op: u32,
    old_src0: u32,
    new_src0: u32,
) -> Option<()> {
    let w = read_u32(code, at)?;
    if w >> 25 != op || (w & 0x1FF) != old_src0 {
        return None;
    }
    write_u32(code, at, (w & !0x1FF) | (new_src0 & 0x1FF))
}

/// Mutates a VOP3 instruction's `src1` (bits 17:9 of word 1) after verifying opcode and old `src1`.
fn patch_vop3_src1(
    code: &mut [u8],
    at: usize,
    op: u32,
    old_src1: u32,
    new_src1: u32,
) -> Option<()> {
    let w0 = read_u32(code, at)?;
    let w1 = read_u32(code, at + 4)?;
    if w0 >> 26 != 0x35 || ((w0 >> 16) & 0x3FF) != op || ((w1 >> 9) & 0x1FF) != old_src1 {
        return None;
    }
    write_u32(
        code,
        at + 4,
        (w1 & !(0x1FF << 9)) | ((new_src1 & 0x1FF) << 9),
    )
}

/// Mutates a VOP3 instruction's `src2` (bits 26:18 of word 1) after verifying opcode and old `src2`.
fn patch_vop3_src2(
    code: &mut [u8],
    at: usize,
    op: u32,
    old_src2: u32,
    new_src2: u32,
) -> Option<()> {
    let w0 = read_u32(code, at)?;
    let w1 = read_u32(code, at + 4)?;
    if w0 >> 26 != 0x35 || ((w0 >> 16) & 0x3FF) != op || ((w1 >> 18) & 0x1FF) != old_src2 {
        return None;
    }
    write_u32(
        code,
        at + 4,
        (w1 & !(0x1FF << 18)) | ((new_src2 & 0x1FF) << 18),
    )
}

/// Mutates both `src1` and `src2` of a VOP3 instruction (`v_lshl_or_b32`).
fn patch_vop3_src1_src2(
    code: &mut [u8],
    at: usize,
    op: u32,
    old_s1: u32,
    old_s2: u32,
    new_s1: u32,
    new_s2: u32,
) -> Option<()> {
    let w0 = read_u32(code, at)?;
    let w1 = read_u32(code, at + 4)?;
    if w0 >> 26 != 0x35
        || ((w0 >> 16) & 0x3FF) != op
        || ((w1 >> 9) & 0x1FF) != old_s1
        || ((w1 >> 18) & 0x1FF) != old_s2
    {
        return None;
    }
    let mask = (0x1FF << 9) | (0x1FF << 18);
    let bits = ((new_s1 & 0x1FF) << 9) | ((new_s2 & 0x1FF) << 18);
    write_u32(code, at + 4, (w1 & !mask) | bits)
}

/// Mutates a DS instruction's 16-bit offset field after verifying opcode and old offset.
fn patch_ds_offset(
    code: &mut [u8],
    at: usize,
    op: u32,
    old_off: u16,
    new_off: u16,
) -> Option<()> {
    let w0 = read_u32(code, at)?;
    if w0 >> 26 != 0x36 || ((w0 >> 18) & 0xFF) != op || (w0 & 0xFFFF) != u32::from(old_off) {
        return None;
    }
    write_u32(code, at, (w0 & !0xFFFF) | u32::from(new_off))
}

/// Rewrites `v_cmpx_gt_u32 exec, 0xffffffc0, v<n>` -> `v_cmpx_le_u32 exec, 128, v<n>`
/// (3 fill passes of 64 entries = 192 entries), preserving `v<n>` from the user's code.
fn patch_fill_loop_cmpx(code: &mut [u8], at: usize) -> Option<()> {
    let w0 = read_u32(code, at)?;
    let w1 = read_u32(code, at + 4)?;
    // VOPC (0x3E), opcode 0xD4 (v_cmpx_gt_u32), src0 = 0xFF (literal), literal = 0xFFFF_FFC0.
    if w0 >> 25 != 0x3E || ((w0 >> 17) & 0xFF) != 0xD4 || (w0 & 0x1FF) != 0xFF || w1 != 0xFFFF_FFC0
    {
        return None;
    }
    let vsrc1 = ((w0 >> 9) & 0xFF) as u8;
    let [nw0, nw1] = encode_v_cmpx_le_u32_lit(vsrc1, 128);
    write_u32(code, at, nw0)?;
    write_u32(code, at + 4, nw1)
}

fn rewrite_temporal_resolve_opaque(code: &mut [u8]) -> Option<()> {
    // Fill (x, y): `v_and_b32 .., 7 -> 15` and `v_lshrrev_b32 .., 3 -> 4`.
    patch_vop2_src0(code, 0x2a8, 0x1B, 0x87, 0x8F)?;
    patch_vop2_src0(code, 0x2ac, 0x16, 0x83, 0x84)?;
    // Fill entry write index: `v_lshl_add_u32 .., 3 -> 4`.
    patch_vop3_src1(code, 0x3a8, 0x346, 0x83, 0x84)?;
    // Position store offset 4 -> 3332 and loop bound 64 -> 192 (3 passes).
    patch_ds_offset(code, 0x478, 0x0D, 4, 3332)?;
    patch_fill_loop_cmpx(code, 0x480)?;
    // Pixel's own entry + column shift reads + 5 position reads offset 4 -> 3332.
    patch_vop3_src1(code, 0x668, 0x346, 0x83, 0x84)?;
    patch_vop3_src2(code, 0x7e8, 0x347, 0x83, 0x84)?;
    for at in [0x868, 0x938, 0xa08, 0xad8, 0xba4] {
        patch_ds_offset(code, at, 0x36, 4, 3332)?;
    }
    Some(())
}

fn rewrite_temporal_resolve_alpha(code: &mut [u8]) -> Option<()> {
    // Fill (x, y): `v_and_b32 .., 7 -> 15` and `v_lshrrev_b32 .., 3 -> 4`.
    patch_vop2_src0(code, 0x2d0, 0x1B, 0x87, 0x8F)?;
    patch_vop2_src0(code, 0x2d4, 0x16, 0x83, 0x84)?;
    // Fill entry write index: `v_lshl_add_u32 .., 3 -> 4`.
    patch_vop3_src1(code, 0x39c, 0x346, 0x83, 0x84)?;
    // Position store offset 4 -> 3332 and loop bound 64 -> 192 (3 passes).
    patch_ds_offset(code, 0x470, 0x0D, 4, 3332)?;
    patch_fill_loop_cmpx(code, 0x478)?;
    // Reads: entry column shifts `<< 3` -> `<< 4` and position reads offset 4 -> 3332.
    patch_vop3_src1(code, 0x8c8, 0x346, 0x83, 0x84)?;
    patch_vop3_src2(code, 0xa48, 0x347, 0x83, 0x84)?;
    patch_ds_offset(code, 0xab0, 0x36, 4, 3332)?;
    patch_vop3_src1(code, 0xb6c, 0x346, 0x83, 0x84)?;
    patch_ds_offset(code, 0xbd0, 0x36, 4, 3332)?;
    patch_vop3_src2(code, 0xc98, 0x347, 0x83, 0x84)?;
    patch_ds_offset(code, 0xd00, 0x36, 4, 3332)?;
    for at in [0xdd8, 0xddc, 0x1008, 0x12b8] {
        patch_vop2_src0(code, at, 0x1A, 0x83, 0x84)?;
    }
    for at in [0x1020, 0x12d0] {
        patch_ds_offset(code, at, 0x36, 4, 3332)?;
    }
    Some(())
}

/// Writes `words` into `code[from..to]`, padding any trailing dwords with `S_NOP`.
fn write_padded(code: &mut [u8], from: usize, to: usize, words: &[u32]) -> Option<()> {
    if to < from || !(to - from).is_multiple_of(4) || words.len() * 4 > to - from {
        return None;
    }
    let slice = code.get_mut(from..to)?;
    for (slot, word) in slice
        .chunks_exact_mut(4)
        .zip(words.iter().copied().chain(std::iter::repeat(S_NOP)))
    {
        slot.copy_from_slice(&word.to_le_bytes());
    }
    Some(())
}

fn rewrite_spatial_filter(
    code: &mut [u8],
    store_coords_base: usize,
    end_early: usize,
    end_final: usize,
) -> Option<()> {
    const S90: u32 = 90;
    // 1. Prologue 0x0..0x28: verify existing three `s_mov_b32` at 0x1c..0x28 and
    //    relocate them to 0x0..0xc, then save entry inputs (s4, exec, s10, pass=0).
    for at in [0x1c, 0x20, 0x24] {
        let w = read_u32(code, at)?;
        if w >> 23 != 0x17D || ((w >> 8) & 0xFF) != 0x03 {
            return None;
        }
    }
    let mut moved = [0u32; 3];
    for (k, at) in [0x1c, 0x20, 0x24].into_iter().enumerate() {
        moved[k] = read_u32(code, at)?;
    }
    let prologue = [
        moved[0],
        moved[1],
        moved[2],
        encode_s_mov_b32(96, 4),          // s96 = s4
        encode_s_mov_b64(94, EXEC_LO),    // s[94:95] = exec
        encode_s_mov_b32(92, 10),         // s92 = s10 (group id)
        encode_s_mov_b32(91, INLINE_ZERO), // s91 = 0 (pass)
    ];
    write_padded(code, 0x0, 0x28, &prologue)?;

    // 2. 0x64..0xc0: compute pass count `s93 = s6 * s6`, set tile `s9 = s92`,
    //    branch around pass-continuation loop block (0x70..0x94) to 0xc0.
    let tile_loop = [
        encode_s_mul_i32(93, 6, 6),             // 0x64: s93 = s6 * s6 (1 or 4)
        encode_s_mov_b32(9, 92),                // 0x68: s9 = s92 (tile = group)
        encode_s_branch(0x6c, 0xc0),            // 0x6c: s_branch 0xc0
        encode_s_add_i32(91, 91, INLINE_ONE),   // 0x70: s91 += 1
        encode_s_cmp_lt_u32(91, 93),            // 0x74: s91 < s93
        encode_s_cbranch_scc0(0x78, 0x94),      // 0x78: done -> s_endpgm
        encode_s_mov_b64(EXEC_LO, 94),          // 0x7c: restore exec
        encode_v_and_b32_inline(0, 0x87, 0),    // 0x80: v0 &= 7
        encode_v_and_b32_inline(1, 0x87, 1),    // 0x84: v1 &= 7
        encode_s_mov_b32(4, 96),                // 0x88: restore s4
        encode_s_mov_b32(5, INLINE_ZERO),       // 0x8c: s5 = 0
        encode_s_branch(0x90, 0x28),            // 0x90: next pass -> 0x28
        S_ENDPGM,                               // 0x94: s_endpgm
    ];
    write_padded(code, 0x64, 0xc0, &tile_loop)?;

    // 3. 0xcc: verify `s_waitcnt` (SOPP op 0x0c) and replace with `s_sub_i32 s90, 2, s6`.
    let wait = read_u32(code, 0xcc)?;
    if wait >> 16 != 0xBF8C {
        return None;
    }
    write_u32(code, 0xcc, encode_s_sub_i32(S90 as u8, INLINE_TWO, 6))?;

    // 4. 0xf0..0x100: verify existing `s_add_i32 s6, s6, -1` at 0xfc and relocate it to 0xf4,
    //    set group-in-tile `s0 = s91`, and scale tile corner `s3, s2` by `s6 - 1`.
    let sub1 = read_u32(code, 0xfc)?;
    if sub1 != encode_s_add_i32(6, 6, INLINE_NEG_ONE) {
        return None;
    }
    let corner = [
        encode_s_mov_b32(0, 91),
        sub1,
        encode_s_lshl_b32(3, 3, 6),
        encode_s_lshl_b32(2, 2, 6),
    ];
    write_padded(code, 0xf0, 0x100, &corner)?;

    // 5. Both `s_endpgm` exits branch to the pass-continuation block at 0x70.
    for at in [end_early, end_final] {
        if read_u32(code, at)? != S_ENDPGM {
            return None;
        }
        write_u32(code, at, encode_s_branch(at, 0x70))?;
    }

    // 6. Four pixel-store coordinate blocks relative to `store_coords_base`
    //    (0x13dc for SpatialFilter_Std, 0x366c for SpatialFilter):
    //    replace inline constant `1` (0x81) with `s90` (`2 - s6`: 1 at half-res, 0 at full-res).
    let b = store_coords_base;
    // (0, 1): v_lshl_or_b32 @ +0x00, v_lshlrev_b32 @ +0x08
    patch_vop3_src1_src2(code, b, 0x36F, 0x81, 0x81, S90, S90)?;
    patch_vop2_src0(code, b + 0x08, 0x1A, 0x81, S90)?;
    // (1, 1): v_lshl_or_b32 @ +0x34, v_lshl_or_b32 @ +0x3c
    patch_vop3_src1_src2(code, b + 0x34, 0x36F, 0x81, 0x81, S90, S90)?;
    patch_vop3_src1_src2(code, b + 0x3c, 0x36F, 0x81, 0x81, S90, S90)?;
    // (1, 0): v_lshlrev_b32 @ +0x80, v_lshl_or_b32 @ +0x84
    patch_vop2_src0(code, b + 0x80, 0x1A, 0x81, S90)?;
    patch_vop3_src1_src2(code, b + 0x84, 0x36F, 0x81, 0x81, S90, S90)?;
    // (0, 0): v_lshlrev_b32 @ +0xc8, v_lshlrev_b32 @ +0xcc
    patch_vop2_src0(code, b + 0xc8, 0x1A, 0x81, S90)?;
    patch_vop2_src0(code, b + 0xcc, 0x1A, 0x81, S90)?;
    Some(())
}

/// Applies the full-resolution Ultra GI reflection rewrite in-place if `native`
/// matches one of the four known console reflection compute shaders.
///
/// Fail-closed: all mutations run on a working copy and verify every expected
/// opcode and operand before committing to `native`. On any mismatch, `native`
/// is left untouched and `false` is returned.
pub(super) fn rewrite(native: &mut NativeProgram) -> bool {
    if native.stage != HwStage::Cs {
        return false;
    }
    let len = native.code.len();
    if ![
        RESOLVE_OPAQUE.0,
        RESOLVE_ALPHA.0,
        SPATIAL_STD.0,
        SPATIAL_FULL.0,
    ]
    .contains(&len)
    {
        return false;
    }
    let fnv = code_key(&native.code);
    if !matches_code(len, fnv) {
        return false;
    }
    let mut copy = native.code.clone();
    let ok = match (len, fnv) {
        RESOLVE_OPAQUE => rewrite_temporal_resolve_opaque(&mut copy).is_some(),
        RESOLVE_ALPHA => rewrite_temporal_resolve_alpha(&mut copy).is_some(),
        SPATIAL_STD => rewrite_spatial_filter(&mut copy, 0x13dc, 0x29c, 0x14dc).is_some(),
        SPATIAL_FULL => rewrite_spatial_filter(&mut copy, 0x366c, 0x2a8, 0x376c).is_some(),
        _ => false,
    };
    if !ok {
        return false;
    }
    native.code = copy;
    // Grow the compute header's LDS granule allocation when `by_hash::lds_bytes`
    // specifies a larger cache (4,608 bytes = 9 * 512 bytes for the two resolves)
    // so both `s.lds_dwords` and `s.title_lds_dwords` (LDS bounds clamp) agree.
    if let Some(bytes) = lds_rule(len, fnv)
        && let StageIo::Cs(cs) = &mut native.io
    {
        let granules = bytes.div_ceil(512).min(0x1FF);
        cs.rsrc2 = (cs.rsrc2 & !(0x1FF << 15)) | (granules << 15);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gfx10::{Encoding, Fields, Operand, decode};

    fn vop2(op: u32, vdst: u8, src0: u16, vsrc1: u8) -> u32 {
        (op & 0x3F) << 25 | u32::from(vdst) << 17 | u32::from(vsrc1) << 9 | u32::from(src0 & 0x1FF)
    }

    fn vop3(op: u32, vdst: u8, src0: u16, src1: u16, src2: u16) -> [u32; 2] {
        [
            0x35 << 26 | (op & 0x3FF) << 16 | u32::from(vdst),
            u32::from(src0 & 0x1FF)
                | u32::from(src1 & 0x1FF) << 9
                | u32::from(src2 & 0x1FF) << 18,
        ]
    }

    fn ds(op: u32, offset: u16, addr: u8, data0: u8, vdst: u8) -> [u32; 2] {
        [
            0x36 << 26 | (op & 0xFF) << 18 | u32::from(offset),
            u32::from(vdst) << 24 | u32::from(data0) << 8 | u32::from(addr),
        ]
    }

    fn v_cmpx_gt_u32_lit(vsrc1: u8, lit: u32) -> [u32; 2] {
        [
            0x7C00_0000 | (0xD4u32) << 17 | u32::from(vsrc1) << 9 | 0xFF,
            lit,
        ]
    }

    fn put(buf: &mut [u8], at: usize, words: &[u32]) {
        for (k, &w) in words.iter().enumerate() {
            buf[at + 4 * k..at + 4 * k + 4].copy_from_slice(&w.to_le_bytes());
        }
    }

    #[test]
    fn encoders_decode_to_expected_gfx10_instructions() {
        let mut code = Vec::new();
        for w in [
            encode_s_mov_b32(96, 4),
            encode_s_mov_b64(94, EXEC_LO),
            encode_s_mov_b32(92, 10),
            encode_s_mov_b32(91, INLINE_ZERO),
            encode_s_mul_i32(93, 6, 6),
            encode_s_sub_i32(90, INLINE_TWO, 6),
            encode_s_add_i32(91, 91, INLINE_ONE),
            encode_s_lshl_b32(3, 3, 6),
            encode_s_cmp_lt_u32(91, 93),
            encode_v_and_b32_inline(0, 0x87, 0),
            encode_v_cmpx_le_u32_lit(7, 128)[0],
            encode_v_cmpx_le_u32_lit(7, 128)[1],
            S_ENDPGM,
        ] {
            code.extend_from_slice(&w.to_le_bytes());
        }
        let insts = decode(&code).expect("decode generated instructions");
        let names: Vec<_> = insts.iter().map(|i| i.name().unwrap_or("?")).collect();
        assert_eq!(
            names,
            [
                "s_mov_b32",
                "s_mov_b64",
                "s_mov_b32",
                "s_mov_b32",
                "s_mul_i32",
                "s_sub_i32",
                "s_add_i32",
                "s_lshl_b32",
                "s_cmp_lt_u32",
                "v_and_b32",
                "v_cmpx_le_u32",
                "s_endpgm",
            ]
        );
        // Verify `v_cmpx_le_u32` carries literal 128 and v7.
        let cmpx = &insts[10];
        assert_eq!(cmpx.encoding, Encoding::Vopc);
        let Fields::Valu(v) = cmpx.fields(true) else {
            panic!("expected valu fields");
        };
        assert_eq!(v.src[0], Operand::Literal(128));
        assert_eq!(v.src[1], Operand::Vector { reg: 7, dwords: 1 });
    }

    #[test]
    fn temporal_resolve_opaque_in_place_rewrite_and_fail_closed() {
        let mut buf = vec![0u8; 8512];
        for chunk in buf.chunks_exact_mut(4) {
            chunk.copy_from_slice(&S_NOP.to_le_bytes());
        }
        put(&mut buf, 0x2a8, &[vop2(0x1B, 11, 0x87, 7), vop2(0x16, 12, 0x83, 7)]);
        put(&mut buf, 0x3a8, &vop3(0x346, 11, 267, 0x83, 268));
        put(&mut buf, 0x478, &ds(0x0D, 4, 19, 12, 0));
        put(&mut buf, 0x480, &v_cmpx_gt_u32_lit(7, 0xFFFF_FFC0));
        put(&mut buf, 0x668, &vop3(0x346, 6, 268, 0x83, 267));
        put(&mut buf, 0x7e8, &vop3(0x347, 39, 12, 268, 0x83));
        for at in [0x868, 0x938, 0xa08, 0xad8, 0xba4] {
            put(&mut buf, at, &ds(0x36, 4, 43, 0, 43));
        }
        put(&mut buf, 0xbb0, &[S_ENDPGM]);

        // Fail-closed test on a corrupted site.
        let mut bad = buf.clone();
        put(&mut bad, 0x478, &[S_NOP, S_NOP]);
        assert!(rewrite_temporal_resolve_opaque(&mut bad).is_none());

        assert!(rewrite_temporal_resolve_opaque(&mut buf).is_some());
        let insts = decode(&buf).expect("rewritten opaque resolve decodes");
        let at = |off: usize| insts.iter().find(|i| i.offset == off).expect("inst at offset");
        assert_eq!(at(0x2a8).name(), Some("v_and_b32"));
        assert_eq!(at(0x2a8).words[0] & 0x1FF, 0x8F);
        assert_eq!(at(0x2ac).name(), Some("v_lshrrev_b32"));
        assert_eq!(at(0x2ac).words[0] & 0x1FF, 0x84);
        assert_eq!(at(0x478).name(), Some("ds_write_b32"));
        assert_eq!(at(0x478).words[0] & 0xFFFF, 3332);
        assert_eq!(at(0x480).name(), Some("v_cmpx_le_u32"));
        assert_eq!(at(0x480).words[1], 128);
        assert_eq!(at(0xba4).words[0] & 0xFFFF, 3332);
    }

    #[test]
    fn spatial_filter_in_place_rewrite_and_fail_closed() {
        let mut buf = vec![0u8; 5504];
        for chunk in buf.chunks_exact_mut(4) {
            chunk.copy_from_slice(&S_NOP.to_le_bytes());
        }
        // Existing three s_mov_b32 at 0x1c..0x28.
        put(
            &mut buf,
            0x1c,
            &[
                encode_s_mov_b32(64, 5),
                encode_s_mov_b32(5, INLINE_ZERO),
                encode_s_mov_b32(65, INLINE_ZERO),
            ],
        );
        // Existing s_waitcnt at 0xcc, s_add_i32 s6, s6, -1 at 0xfc.
        put(&mut buf, 0xcc, &[0xBF8C_0F70]);
        put(&mut buf, 0xfc, &[encode_s_add_i32(6, 6, INLINE_NEG_ONE)]);
        // Conditional jump from 0x298 to the 0x13dc store block so `decode(&buf)` reaches both exits.
        put(&mut buf, 0x298, &[encode_s_cbranch_scc0(0x298, 0x13dc)]);
        // Two exits.
        put(&mut buf, 0x29c, &[S_ENDPGM]);
        put(&mut buf, 0x14dc, &[S_ENDPGM]);
        // Four coordinate store blocks at base 0x13dc.
        let b = 0x13dc;
        put(&mut buf, b, &vop3(0x36F, 8, 257, 0x81, 0x81));
        put(&mut buf, b + 0x08, &[vop2(0x1A, 7, 0x81, 0)]);
        put(&mut buf, b + 0x34, &vop3(0x36F, 3, 257, 0x81, 0x81));
        put(&mut buf, b + 0x3c, &vop3(0x36F, 2, 256, 0x81, 0x81));
        put(&mut buf, b + 0x80, &[vop2(0x1A, 3, 0x81, 1)]);
        put(&mut buf, b + 0x84, &vop3(0x36F, 2, 256, 0x81, 0x81));
        put(&mut buf, b + 0xc8, &[vop2(0x1A, 3, 0x81, 1)]);
        put(&mut buf, b + 0xcc, &[vop2(0x1A, 2, 0x81, 0)]);

        // Fail-closed test on unexpected 0xcc instruction.
        let mut bad = buf.clone();
        put(&mut bad, 0xcc, &[S_NOP]);
        assert!(rewrite_spatial_filter(&mut bad, 0x13dc, 0x29c, 0x14dc).is_none());

        assert!(rewrite_spatial_filter(&mut buf, 0x13dc, 0x29c, 0x14dc).is_some());
        let insts = decode(&buf).expect("rewritten spatial filter decodes");
        let at = |off: usize| insts.iter().find(|i| i.offset == off).expect("inst at offset");
        assert_eq!(at(0x0).words[0], encode_s_mov_b32(64, 5));
        assert_eq!(at(0x64).name(), Some("s_mul_i32"));
        assert_eq!(at(0x6c).name(), Some("s_branch"));
        assert_eq!(at(0x70).name(), Some("s_add_i32"));
        assert_eq!(at(0x94).name(), Some("s_endpgm"));
        assert_eq!(at(0xcc).name(), Some("s_sub_i32"));
        assert_eq!(at(0xf0).name(), Some("s_mov_b32"));
        assert_eq!(at(0x29c).name(), Some("s_branch"));
        assert_eq!(at(0x14dc).name(), Some("s_branch"));
        assert_eq!((at(b).words[1] >> 9) & 0x1FF, 90);
        assert_eq!((at(b).words[1] >> 18) & 0x1FF, 90);
        assert_eq!(at(b + 0x08).words[0] & 0x1FF, 90);
        assert_eq!(at(b + 0xcc).words[0] & 0x1FF, 90);
    }
}
