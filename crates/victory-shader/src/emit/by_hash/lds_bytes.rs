// The entries of `by_hash::lds_bytes`: per-program LDS byte allocation
// overrides keyed by original code length and FNV-1a (64-bit) fingerprint, for
// the Ultra GI full-resolution reflection temporal resolves widened from 8 to
// 16 entries per column by `emit::reflection_fullres`. Data, not translator
// source: each program's cache key takes what matches it (`emit::rules_for`).
// Ported from `vodka-main` (GPL-3.0-or-later).

pub(crate) const LDS_BYTES: &[(usize, u64, u32)] = &[
    // 71883e40620a567a, CS_TemporalResolve2_Opaque_FrameStatistics:
    // LDS[0] flag + colours at 260 + 12*entry + positions at 3332 + 4*entry
    // for 256 entries = 4,356 bytes, rounded to 512-byte granule = 4,608 bytes.
    (8512, 0x425f_4f8e_ab8c_7578, 4608),
    // 34992f2b65a789a5, TemporalResolve1_Alpha: same 16x16 cache layout = 4,608 bytes.
    (9728, 0x4a91_3b36_d8c4_f41d, 4608),
];
