//! Every lane still in two tiled light programs writes the tile's column, not the one lane
//! the program picks (`VICTORY_WATER_ALL_WRITE=0`: as built).
//!
//! The programs work out each tile's light with wave sums, and one lane stores the result,
//! the same in every lane. On a host of 32-lane waves that lane's mask selected none of the
//! lanes in many tiles (cause in the translation not found), and those tiles kept no light.
//! Here the instruction that narrows EXEC to that lane becomes a move of EXEC, so the lanes
//! all store the same values, each at its own column.

// The two programs and the instruction at each site (`s_and_saveexec_b64 sD, sM` -> `s_mov_b64 sD,
// exec`) are the title profile's (role `tiled_light_writers`, its code patches): none in this tree.

pub(super) fn on() -> bool {
    std::env::var("VICTORY_WATER_ALL_WRITE").map_or(true, |v| v.trim() != "0")
}
