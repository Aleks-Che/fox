// The entries of `emit::fold_named`: the texts a container holding one of them
// is not folded for by default. Data, not translator source: each program's
// cache key takes the entries its container holds (`emit::rules_for`).
//
// The particle light atlas programs (`ptfx_CS_lightAtlas_Sprite` and `_Trail`, game
// build 1.0.2.1) are clustered-lighting loops: the wave takes the min and max of its
// lanes' light-grid cells, ORs its lanes' light masks one 32-light word at a time and
// walks the set bits (`s_ff1`), each lane taking only the lights of its own mask. Every
// wave operation is a union, so each 32-lane half doing it on its own (`local waves`)
// gives every lane the same lights: exact, no LDS, no barrier. Folded they hold 2 x 129
// VGPRs a host lane (past the 255 an NVIDIA thread has, so they spill) and walk the
// 64-lane union with both halves' work in every step: 13 to 124 ms a frame of card time
// indoors on an RTX 5070, where many lights meet many particles.

pub(crate) const UNFOLDED_BY_DEFAULT: &[&str] = &["lightAtlas"];
