// The entries of `by_hash::rounded_point_samples`: programs whose point samples
// through an immediate non-truncating point sampler nudge normalized
// coordinates by `(1.0 / 512.0) / float(dim)` on explicit-level non-cube reads
// so NVIDIA matches console rounding at non-POT texel edges. Data, not
// translator source: each program's cache key takes what matches it
// (`emit::rules_for`). Ported from `larp-main` (GPL-3.0-or-later).

pub(crate) const ROUNDED_POINT_SAMPLES: &[u64] = &[
    // cascadeshadows_processing:CS_MinMaxGenerateMipMaps, the sun shadow's min/max pyramid.
    // Levels 4 to 7 are built by point-sampling the level before at the corners of each 2x2
    // block (nine `image_sample_l`, through an immediate point sampler with its truncation bit
    // clear), at u = n * (1 / w). The console rounds there and reads texel n; NVIDIA's sampler
    // reads n - 1 for most n when w is not a power of two (the sun shadow's atlas is 1280 wide
    // at medium and 1536 at low). Those levels then hold blocks one texel up and left, and the
    // tile classifier that reads them (9991e29f) calls 16x16 tiles of lit ground shadowed.
    0x52a8_6f2c_41d1_882b,
];
