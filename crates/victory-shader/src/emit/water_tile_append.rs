//! The wave-wide allocation of two tile lists on wave32, as the title profile patches it.
//!
//! A tile-list program puts each tile in one of two lists for the light programs after
//! it. It reserves the list slots for the whole console wave at once: the first lane adds
//! the wave's count to the list's counter and every lane takes its slot from that base and
//! its place among the running lanes. On a host of 32-lane waves the console wave is two
//! host waves, and that hand-over across them went wrong for some waves: two tiles in one
//! slot, a tile in none (entries repeated in a replay), and the tiles left
//! out kept no light.
//!
//! Here each lane reserves its own slot with an atomic add of one: right at any wave
//! size; only the order within a list changes, which the tiled programs do not depend on.
//!
//! Port of VIctory-NVIDIA 69e7e009 (xss3009, "Fix transmission tile allocation on wave32
//! hosts", GPL-3.0). `VICTORY_WATER_TILE_APPEND=0` leaves the program as it is.

// The program, and the patches that reserve one slot per lane (role `tile_list_append`) and send
// the tiles with local lights to the plain list (role `tile_list_local_plain`), are the title
// profile's code patches: none in this tree.

/// Whether the rewrite is on (`VICTORY_WATER_TILE_APPEND=0`: off).
pub(super) fn on() -> bool {
    std::env::var("VICTORY_WATER_TILE_APPEND").map_or(true, |v| v.trim() != "0")
}

/// Whether the tiles with local lights go to the plain list (`VICTORY_WATER_LOCAL_PLAIN=0`:
/// to their own list, as built).
///
/// The program with local lights, which lights those tiles, does not end on a host of
/// 32-lane waves: its lanes loop until the translation's round limit stops the program, so
/// the tiles keep no light at all and the one dispatch costs the card several milliseconds.
/// In the plain list the other program lights them as any other tile, without the local
/// lights' share.
pub(super) fn local_plain() -> bool {
    std::env::var("VICTORY_WATER_LOCAL_PLAIN").map_or(true, |v| v.trim() != "0")
}
