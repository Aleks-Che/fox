// The entries of `by_hash::loops_open`: programs of `STRIPPED_GONE` whose
// stripped forms leave out the cautious half of the stall guard
// (`ir::loops_open`), because their marks already exit every loop of a region
// for a wave with no lane left while preserving the cautious guard for water
// volumetrics (`CS_TransmissionVolumetrics_Tiled`). Data, not translator
// source: each program's cache key takes what matches it (`emit::rules_for`).
// Ported from `vodka-main` (GPL-3.0-or-later).

pub(crate) const LOOPS_OPEN: &[u64] = &[
    0xd7db57731ada919b, // CS_ShadowRenderTiledCascadesAlphaPPPC
    0xb4b0427232707598, // CS_ShadowRenderTiledMiscHairPPPC
    0xabd7a22106898c66, // CS_ShadowRenderTiledMiscHairAlphaPPPC
    0xf133e35efed2a48a, // CS_ShadowRenderTiledCascadesAlphaCBPPPC
    0x20b78ee12ecdb57d, // CS_ShadowRenderTiledCascadesCBPPPC
    0xce79e9eba7ae0348, // CS_ShadowRenderTiledCascadesPPPC
    0xfa0bd10a35bfef3c, // CS_ShadowRenderTiledMiscAlphaPPPC
    0x922e1d0ee1e19a85, // CS_ShadowRenderTiledCascadesAlphaCB
    0xbe6ce5d849d51127, // CS_ShadowRenderTiledCascadesCB
];
