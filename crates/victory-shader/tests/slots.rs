//! C1 — the slot registry's collision test: our root SRV (`t<n>`), root UAV
//! (`u<n>`) and user-data (`RootType::Other`) numbers are pairwise disjoint
//! within each class, the implicit `+1` halves of paired address codes are
//! taken, and the planned larp mappings (r5 §4.2–4.3: RTAS, USER_RTAS, TABLES,
//! RT_COUNTS, QUAD_MASK, GROUP_BASE) land on numbers we do not use.
//!
//! A number in the t- and u-space is a different register (t252 TABLE_STRIDES
//! vs u252 MEET): only t/t and u/u pairs can collide. Here, not in `src/`:
//! the registry (`emit/shader.rs`) is a core source, and a test added to it
//! would change every kept translation's key.

use victory_shader::emit::{
    ROOT_CBV_SPACE, SLOT_CODE_TABLE, SLOT_FAULTS, SLOT_MEET, SLOT_MEMORY, SLOT_PAIR_MISSES,
    SLOT_SAMPLED, SLOT_STRIDES, SLOT_TABLE_STRIDES, SLOT_VIEW_ADDRESSES, SLOT_WAVE_SCRATCH,
    USER_DISPATCH_THREADS_X, USER_GROUPS_X, USER_GROUPS_Y, USER_MEMORY_BASE, USER_PIXEL_MASK,
    USER_ROOT_ADDRESS, USER_VIEW_ADDRESS, USER_VIEW_BIAS,
};

/// Our root SRVs, `t<n>` in [`ROOT_CBV_SPACE`].
const OURS_T: &[(&str, u8)] = &[
    ("SLOT_CODE_TABLE", SLOT_CODE_TABLE),
    ("SLOT_VIEW_ADDRESSES", SLOT_VIEW_ADDRESSES),
    ("SLOT_TABLE_STRIDES", SLOT_TABLE_STRIDES),
    ("SLOT_MEMORY", SLOT_MEMORY),
    ("SLOT_STRIDES", SLOT_STRIDES),
];

/// Our root UAVs, `u<n>` in [`ROOT_CBV_SPACE`].
const OURS_U: &[(&str, u8)] = &[
    ("SLOT_WAVE_SCRATCH", SLOT_WAVE_SCRATCH),
    ("SLOT_PAIR_MISSES", SLOT_PAIR_MISSES),
    ("SLOT_SAMPLED", SLOT_SAMPLED),
    ("SLOT_MEET", SLOT_MEET),
    ("SLOT_FAULTS", SLOT_FAULTS),
];

/// Our user-data codes (`RootType::Other`), with the implicit `+1` halves of
/// the paired 64-bit addresses: `USER_VIEW_ADDRESS + 1` (0x102, the address's
/// bits from 32 up, `descriptor_data.rs`) and `USER_ROOT_ADDRESS + 1` (0x105,
/// `lower.rs`). Those two are NOT free.
const OURS_USER: &[(&str, u32)] = &[
    ("USER_MEMORY_BASE", USER_MEMORY_BASE),
    ("USER_VIEW_ADDRESS", USER_VIEW_ADDRESS),
    ("USER_VIEW_ADDRESS+1 (hi half)", USER_VIEW_ADDRESS + 1),
    ("USER_VIEW_BIAS", USER_VIEW_BIAS),
    ("USER_ROOT_ADDRESS", USER_ROOT_ADDRESS),
    ("USER_ROOT_ADDRESS+1 (hi half)", USER_ROOT_ADDRESS + 1),
    ("USER_DISPATCH_THREADS_X", USER_DISPATCH_THREADS_X),
    ("USER_PIXEL_MASK", USER_PIXEL_MASK),
    ("USER_GROUPS_X", USER_GROUPS_X),
    ("USER_GROUPS_Y", USER_GROUPS_Y),
];

fn assert_disjoint(class: &str, slots: &[(&str, u32)]) {
    for (i, (a, x)) in slots.iter().enumerate() {
        for (b, y) in &slots[i + 1..] {
            assert_ne!(x, y, "{class} collision: {a} and {b} both at {x}");
        }
    }
}

#[test]
fn our_slots_are_disjoint_within_each_class() {
    assert_eq!(ROOT_CBV_SPACE, 1, "the root descriptors' space");
    let t: Vec<(&str, u32)> = OURS_T.iter().map(|&(n, v)| (n, u32::from(v))).collect();
    let u: Vec<(&str, u32)> = OURS_U.iter().map(|&(n, v)| (n, u32::from(v))).collect();
    assert_disjoint("t (root SRV)", &t);
    assert_disjoint("u (root UAV)", &u);
    assert_disjoint("USER (RootType::Other)", OURS_USER);
    // The implicit halves are where the audit thought free numbers were.
    assert_eq!(USER_VIEW_ADDRESS + 1, 0x102);
    assert_eq!(USER_ROOT_ADDRESS + 1, 0x105);
}

/// The planned larp mappings (r5 §4.2): RTAS takes four consecutive t slots
/// (t245..=t248, not larp's own t248..=t251 which collides with our t249/t250),
/// USER_RTAS four codes (0x10b..=0x10e, not 0x105..=0x108), TABLES t247 (not
/// t252), RT_COUNTS u247/u246 (not u252), QUAD_MASK 0x107 (not 0x109),
/// GROUP_BASE 0x10f (not 0x104). None may land on a number we use. (Whether
/// the larp plan's own mappings overlap each other — TABLES within the RTAS
/// range — is the plan's affair, not this registry's.)
#[test]
fn planned_larp_mappings_do_not_collide_with_ours() {
    let t: Vec<u32> = OURS_T.iter().map(|&(_, v)| u32::from(v)).collect();
    let u: Vec<u32> = OURS_U.iter().map(|&(_, v)| u32::from(v)).collect();
    let user: Vec<u32> = OURS_USER.iter().map(|&(_, v)| v).collect();

    for slot in 245..=248 {
        assert!(!t.contains(&slot), "larp RTAS view t{slot} collides with ours");
    }
    for code in 0x10b..=0x10e {
        assert!(!user.contains(&code), "larp USER_RTAS+{code:#x} collides with ours");
    }
    assert!(!t.contains(&247), "larp TABLES t247 collides with ours");
    for slot in [246, 247] {
        assert!(!u.contains(&slot), "larp RT_COUNTS u{slot} collides with ours");
    }
    assert!(!user.contains(&0x107), "larp QUAD_MASK 0x107 collides with ours");
    assert!(!user.contains(&0x10f), "larp GROUP_BASE 0x10f collides with ours");
}

/// The free numbers r5 §4.3 names are free in this registry: 246/247/248 in
/// both slot classes, and the user codes 0x107, 0x10b..=0x10f.
#[test]
fn the_free_numbers_are_free() {
    let t: Vec<u32> = OURS_T.iter().map(|&(_, v)| u32::from(v)).collect();
    let u: Vec<u32> = OURS_U.iter().map(|&(_, v)| u32::from(v)).collect();
    let user: Vec<u32> = OURS_USER.iter().map(|&(_, v)| v).collect();
    for slot in [246, 247, 248] {
        assert!(!t.contains(&slot), "t{slot} should be free");
        assert!(!u.contains(&slot), "u{slot} should be free");
    }
    for code in [0x107, 0x10b, 0x10c, 0x10d, 0x10e, 0x10f] {
        assert!(!user.contains(&code), "USER {code:#x} should be free");
    }
    // And the two the audit wrongly called free are taken.
    assert!(user.contains(&0x102), "0x102 is the view address's hi half");
    assert!(user.contains(&0x105), "0x105 is the root address's hi half");
}
