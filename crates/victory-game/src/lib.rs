//! Everything specific to the title: its container formats, build
//! identities, and the hooks we place in its code (located by per-build
//! offsets or byte-pattern signatures). What may and may not be stored here
//! is defined in docs/asset-policy.md.

pub mod hooks;
pub mod pad;
pub mod prompts;
pub mod settings;
pub mod sgd5;

/// A specific build of the title executable we know how to run.
#[derive(Debug, Clone, Copy)]
pub struct KnownBuild {
    /// Our own label, e.g. "1.0.0 retail".
    pub label: &'static str,
    /// BLAKE3 of the original executable, hex.
    pub blake3: &'static str,
    /// Checked offsets for the button prompt hook (`VICTORY_PROMPTS`).
    pub key_prompts: prompts::HookOffsets,
    /// Camera turn-rate clamp removal patch (`0x87_52D4`, `ja +0x326` -> 6x NOP)
    /// for crisp DLSS/FSR/FG motion vectors during fast mouse flicks.
    pub turn_limit: Option<hooks::Load>,
}

/// Builds we support. The Series X master 1.0.2.1 — the same build the
/// larp-main fork targets (its only `KNOWN_BUILD`), so its checked hook
/// offsets and byte signatures port to us 1:1. Every hook still verifies the
/// prologue/slot before installing and disables itself on a mismatch.
pub const KNOWN_BUILDS: &[KnownBuild] = &[KnownBuild {
    label: "Xbox Series master 1.0.2.1",
    blake3: "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93",
    key_prompts: prompts::HookOffsets {
        movie_address_builder: prompts::PointerOffset(0x62f_3388),
        string_assign: prompts::CodeOffset(0xeb_ba60),
        class_lookup: prompts::CodeOffset(0x58f_2b90),
        // push rsi; push rdi; push rbx; sub rsp, 0x60
        class_lookup_entry: &[0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x60],
    },
    turn_limit: Some(hooks::TURN_LIMIT_1_0_2_1),
}];

/// Looks up a build by the BLAKE3 hash of its executable.
pub fn identify(blake3_hex: &str) -> Option<&'static KnownBuild> {
    KNOWN_BUILDS
        .iter()
        .find(|b| b.blake3.eq_ignore_ascii_case(blake3_hex))
}
