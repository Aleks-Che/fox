//! Recognising the few instructions a console's CPU (a Zen 2 core) runs that a
//! PC's CPU may lack, at the address an illegal-instruction fault reports.
//!
//! The design is this project's own, made for this emulator: the [`Insn`]
//! shape (one SSE4a variant whose field comes from a [`Field`]; CLZERO's
//! address size settled here rather than by the caller), the [`Cursor`] every
//! byte is read through, and the way prefixes are read. The encodings come
//! from AMD's AMD64 Architecture Programmer's Manual (CLZERO, RDPRU, MONITORX,
//! MWAITX, EXTRQ, INSERTQ) and Intel's Software Developer's Manual (CLWB,
//! RDPID; legacy prefixes, REX, ModRM and SIB), not from another project's
//! decoder.
//!
//! Only what the emulation needs is decoded: which instruction it is, the
//! operands it acts on, and its length, so that execution can go on after it.
//! Anything else is `None`, and the fault is left to whoever comes next.

/// A console-only instruction found at a faulting address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Insn {
    /// CLWB (`66 0F AE /6`, memory operand): write a cache line back. Nothing
    /// to do on a PC beyond going on.
    Clwb,
    /// CLZERO (`0F 01 FC`): zero the 64-byte cache line rAX points into.
    /// `addr32`: an address-size prefix (67) makes the address EAX,
    /// zero-extended.
    Clzero { addr32: bool },
    /// The zeroing loop compilers emit around CLZERO, 12 bytes with no prefix,
    /// taken as one instruction: `clzero; add rax, 64; cmp rax, <bound>; jb`
    /// back to the CLZERO. It zeroes from rAX's cache line up to the address
    /// in general register `bound` (0-15, in CONTEXT's order).
    ClzeroLoop { bound: u8 },
    /// RDPRU (`0F 01 FD`): the processor register ECX selects into EDX:EAX.
    Rdpru,
    /// MONITORX (`0F 01 FA`): arm address monitoring; nothing here depends on
    /// its operands.
    Monitorx,
    /// MWAITX (`0F 01 FB`): wait for a monitored write, or a timeout.
    Mwaitx,
    /// RDPID (`F3 0F C7 /7`, register operand): the processor's id into
    /// general register `reg` (0-15).
    Rdpid { reg: u8 },
    /// AMD's SSE4a bit-field instructions: `op` on a field of the low quadword
    /// of XMM `xmm`, whose length and index `field` gives.
    Sse4a { op: FieldOp, xmm: u8, field: Field },
    /// UD2 (`0F 0B`): the defined illegal instruction; reported so the caller
    /// can tell it from the rest and leave it alone.
    Ud2,
}

/// What an SSE4a instruction does with its field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldOp {
    /// EXTRQ (`66 0F 78 /0 ib ib`, `66 0F 79 /r`): the field, shifted down and
    /// zero-extended, becomes the low quadword.
    Extract,
    /// INSERTQ (`F2 0F 78 /r ib ib`, `F2 0F 79 /r`): the low bits of XMM
    /// `from`'s low quadword are written into the field; the other bits stay.
    Insert { from: u8 },
}

/// Where an SSE4a instruction's field length and bit index come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    /// The instruction's two immediate bytes, length first, as encoded (both
    /// taken mod 64 when used, a length of 0 meaning 64).
    Imm { len: u8, idx: u8 },
    /// XMM register `n`: the length in bits 5:0 and the index in bits 13:8 of
    /// its low quadword for EXTRQ, of its high quadword for INSERTQ (where `n`
    /// is the source as well).
    Reg(u8),
}

/// An instruction found, and how many bytes it takes, prefixes included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Found {
    pub insn: Insn,
    pub len: usize,
}

/// The width in bits of an EXTRQ or INSERTQ field: the low six bits of `len`,
/// 0 standing for 64.
fn bits_of(len: u8) -> u32 {
    match u32::from(len & 0x3f) {
        0 => 64,
        n => n,
    }
}

/// A mask of the low `n` bits (all of them for 64 and more).
fn low_bits(n: u32) -> u64 {
    if n >= 64 { u64::MAX } else { (1u64 << n) - 1 }
}

/// EXTRQ on a low quadword `v`: `len` bits starting at bit `idx` (each of the
/// two counted mod 64, with 0 as the length standing for 64), moved down to
/// bit 0 with zeros above. When `idx + len` is more than 64 the manual gives
/// no defined result; this function then returns `v`'s bits from `idx` up to
/// bit 63 and zeros beyond them.
pub fn extrq(v: u64, len: u8, idx: u8) -> u64 {
    let from = u32::from(idx & 0x3f);
    (v >> from) & low_bits(bits_of(len))
}

/// INSERTQ's result for a low quadword `dst`: the low `len` bits of `src` put
/// at bit `idx` (as [`extrq`] counts them), the other bits of `dst` kept.
pub fn insertq(dst: u64, src: u64, len: u8, idx: u8) -> u64 {
    let at = u32::from(idx & 0x3f);
    let field = low_bits(bits_of(len)) << at;
    (dst & !field) | ((src << at) & field)
}

/// A read position over the bytes found at the faulting address. A read past
/// their end gives `None`, so an instruction cut short is never decoded.
#[derive(Clone, Copy)]
struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    /// The byte `ahead` places after the position, left where it is.
    fn look(&self, ahead: usize) -> Option<u8> {
        self.bytes.get(self.pos + ahead).copied()
    }

    /// The byte at the position, taken.
    fn byte(&mut self) -> Option<u8> {
        let b = self.look(0)?;
        self.pos += 1;
        Some(b)
    }

    /// Steps over `n` bytes, if that many are left.
    fn skip(&mut self, n: usize) -> Option<()> {
        if self.bytes.len() - self.pos < n {
            return None;
        }
        self.pos += n;
        Some(())
    }

    /// Whether the bytes at the position are `want`; taken if they are.
    fn eat(&mut self, want: &[u8]) -> bool {
        let here = self.bytes[self.pos..].starts_with(want);
        if here {
            self.pos += want.len();
        }
        here
    }
}

/// A ModRM byte's three fields; `reg` and `rm` as written, before REX.
#[derive(Clone, Copy)]
struct ModRm {
    mode: u8,
    reg: u8,
    rm: u8,
}

impl ModRm {
    fn split(b: u8) -> Self {
        Self {
            mode: b >> 6,
            reg: (b >> 3) & 7,
            rm: b & 7,
        }
    }

    /// Whether the operand is a register (mode 3) rather than memory.
    fn is_register(self) -> bool {
        self.mode == 3
    }
}

/// What the bytes in front of the opcode say.
#[derive(Default)]
struct Prefixes {
    /// 66, operand size.
    opsize: bool,
    /// 67, address size.
    addr32: bool,
    /// The last of F2 and F3, if any.
    repeat: Option<u8>,
    /// The REX byte right before the opcode, 0 if none.
    rex: u8,
}

impl Prefixes {
    /// What REX.R adds to the reg field's register number.
    fn rex_r(&self) -> u8 {
        (self.rex & 4) << 1
    }

    /// What REX.B adds to the r/m field's register number.
    fn rex_b(&self) -> u8 {
        (self.rex & 1) << 3
    }
}

/// A legacy prefix: operand and address size, the two repeat prefixes,
/// segment overrides and LOCK.
fn is_legacy(b: u8) -> bool {
    matches!(
        b,
        0x26 | 0x2e | 0x36 | 0x3e | 0x64 | 0x65 | 0x66 | 0x67 | 0xf0 | 0xf2 | 0xf3
    )
}

fn is_rex(b: u8) -> bool {
    (0x40..=0x4f).contains(&b)
}

/// Takes the prefixes at the cursor, leaving it at the opcode. A REX byte
/// with a legacy prefix after it is passed over, as the processor ignores it;
/// one the opcode follows directly is the REX that counts.
fn read_prefixes(cur: &mut Cursor<'_>) -> Prefixes {
    let mut p = Prefixes::default();
    while let Some(b) = cur.look(0) {
        match b {
            0x66 => p.opsize = true,
            0x67 => p.addr32 = true,
            0xf2 | 0xf3 => p.repeat = Some(b),
            // Segment overrides and LOCK: part of the length, nothing more.
            _ if is_legacy(b) => {}
            _ if is_rex(b) && cur.look(1).is_some_and(is_legacy) => {}
            _ => break,
        }
        cur.pos += 1;
    }
    if let Some(b) = cur.look(0).filter(|&b| is_rex(b)) {
        p.rex = b;
        cur.pos += 1;
    }
    p
}

/// Steps over the rest of a memory operand whose ModRM `m` is taken already:
/// a SIB byte when r/m is 4, then the displacement, 1 byte in mode 1 and 4 in
/// mode 2. In mode 0 there is one only for "no base" (r/m 5, RIP-relative, or
/// a SIB base of 5), of 4 bytes.
fn skip_memory_operand(cur: &mut Cursor<'_>, m: ModRm) -> Option<()> {
    let sib_base = if m.rm == 4 { Some(cur.byte()? & 7) } else { None };
    let displacement = match m.mode {
        1 => 1,
        2 => 4,
        _ if sib_base.unwrap_or(m.rm) == 5 => 4,
        _ => 0,
    };
    cur.skip(displacement)
}

/// After a CLZERO, the rest of the loop compilers emit around it, if it is
/// there: `add rax, 64` (48 83 C0 40), `cmp rax, <bound>` (48 or 4C, 39, a
/// register ModRM with rAX in r/m) and `jb` back to the CLZERO (72 F4). Taken
/// whole if it is, with the bound register's number; left alone if not.
fn zero_loop(cur: &mut Cursor<'_>) -> Option<u8> {
    let mut ahead = *cur;
    if !ahead.eat(&[0x48, 0x83, 0xc0, 0x40]) {
        return None;
    }
    let rex = ahead.byte().filter(|&b| b == 0x48 || b == 0x4c)?;
    if ahead.byte()? != 0x39 {
        return None;
    }
    let cmp = ModRm::split(ahead.byte()?);
    if !cmp.is_register() || cmp.rm != 0 || !ahead.eat(&[0x72, 0xf4]) {
        return None;
    }
    *cur = ahead;
    Some(cmp.reg + if rex == 0x4c { 8 } else { 0 })
}

/// CLWB: `66 0F AE /6` with a memory operand. With F2 or F3 in front, or a
/// register operand, the same opcode is another instruction.
fn clwb(cur: &mut Cursor<'_>, pre: &Prefixes) -> Option<Insn> {
    let m = ModRm::split(cur.byte()?);
    if !pre.opsize || pre.repeat.is_some() || m.reg != 6 || m.is_register() {
        return None;
    }
    skip_memory_operand(cur, m)?;
    Some(Insn::Clwb)
}

/// RDPID: `F3 0F C7 /7` with a register operand.
fn rdpid(cur: &mut Cursor<'_>, pre: &Prefixes) -> Option<Insn> {
    let m = ModRm::split(cur.byte()?);
    if pre.repeat != Some(0xf3) || !m.is_register() || m.reg != 7 {
        return None;
    }
    Some(Insn::Rdpid {
        reg: m.rm + pre.rex_b(),
    })
}

/// EXTRQ (66) or INSERTQ (F2) after its opcode byte, 78 (the field in two
/// immediates) or 79 (the field in a register); register operands only. F3
/// with these opcodes, or neither prefix, is not decoded.
fn sse4a(cur: &mut Cursor<'_>, pre: &Prefixes, opcode: u8) -> Option<Insn> {
    let m = ModRm::split(cur.byte()?);
    if !m.is_register() {
        return None;
    }
    let (reg, rm) = (m.reg + pre.rex_r(), m.rm + pre.rex_b());
    let immediate = opcode == 0x78;
    let insert = match pre.repeat {
        Some(0xf2) => true,
        None if pre.opsize => false,
        _ => return None,
    };
    // EXTRQ's immediate form names its one register in r/m and has /0 in reg.
    if !insert && immediate && m.reg != 0 {
        return None;
    }
    let field = if immediate {
        Field::Imm {
            len: cur.byte()?,
            idx: cur.byte()?,
        }
    } else {
        Field::Reg(rm)
    };
    let (op, xmm) = match (insert, immediate) {
        (true, _) => (FieldOp::Insert { from: rm }, reg),
        (false, true) => (FieldOp::Extract, rm),
        (false, false) => (FieldOp::Extract, reg),
    };
    Some(Insn::Sse4a { op, xmm, field })
}

/// The console-only instruction at the start of `code`, and its length in
/// bytes (prefixes included); `None` if it is none of them, or `code` ends
/// inside it.
pub fn decode(code: &[u8]) -> Option<Found> {
    let mut cur = Cursor::new(code);
    let pre = read_prefixes(&mut cur);
    let unprefixed = cur.pos == 0;
    if cur.byte()? != 0x0f {
        return None;
    }
    let insn = match cur.byte()? {
        0x01 => match cur.byte()? {
            0xfc => {
                // The whole loop, when it is one and has no prefix: emulated
                // as one, it faults once instead of once a cache line.
                let bound = if unprefixed { zero_loop(&mut cur) } else { None };
                match bound {
                    Some(bound) => Insn::ClzeroLoop { bound },
                    None => Insn::Clzero { addr32: pre.addr32 },
                }
            }
            0xfd => Insn::Rdpru,
            0xfa => Insn::Monitorx,
            0xfb => Insn::Mwaitx,
            _ => return None,
        },
        0x0b => Insn::Ud2,
        0xae => clwb(&mut cur, &pre)?,
        0xc7 => rdpid(&mut cur, &pre)?,
        opcode @ (0x78 | 0x79) => sse4a(&mut cur, &pre, opcode)?,
        _ => return None,
    };
    Some(Found { insn, len: cur.pos })
}

#[cfg(test)]
mod tests {
    use super::FieldOp::{Extract, Insert};
    use super::Insn::{self, *};
    use super::{Field, Found, decode, extrq, insertq};

    /// What [`decode`] makes of `code`, as (instruction, length).
    fn dec(code: &[u8]) -> Option<(Insn, usize)> {
        decode(code).map(|Found { insn, len }| (insn, len))
    }

    /// Each `code` decodes to what it is paired with; a failure names the bytes.
    fn expect(cases: &[(&[u8], Option<(Insn, usize)>)]) {
        for &(code, want) in cases {
            assert_eq!(dec(code), want, "{code:02x?}");
        }
    }

    /// EXTRQ on XMM `xmm`.
    fn extract(xmm: u8, field: Field) -> Insn {
        Sse4a {
            op: Extract,
            xmm,
            field,
        }
    }

    /// INSERTQ into XMM `xmm`, from XMM `from`.
    fn insert(xmm: u8, from: u8, field: Field) -> Insn {
        Sse4a {
            op: Insert { from },
            xmm,
            field,
        }
    }

    /// A field given by the two immediates.
    fn imm(len: u8, idx: u8) -> Field {
        Field::Imm { len, idx }
    }

    /// The instructions whose operands do not matter here, with other bytes
    /// after them.
    #[test]
    fn instructions_without_operands() {
        expect(&[
            (&[0x0f, 0x01, 0xfd, 0xc3], Some((Rdpru, 3))),
            (&[0x0f, 0x01, 0xfa, 0x90], Some((Monitorx, 3))),
            (&[0x0f, 0x01, 0xfb, 0x90], Some((Mwaitx, 3))),
            (&[0x0f, 0x0b, 0xcc], Some((Ud2, 2))),
        ]);
    }

    /// A single CLZERO, and the address-size prefix that makes its address
    /// EAX (counted in the length too).
    #[test]
    fn clzero_carries_its_address_size() {
        expect(&[
            (&[0x0f, 0x01, 0xfc, 0x90], Some((Clzero { addr32: false }, 3))),
            (&[0x67, 0x0f, 0x01, 0xfc], Some((Clzero { addr32: true }, 4))),
        ]);
    }

    /// The CLZERO loop is taken whole, with its bound register from the CMP's
    /// reg field and REX.R.
    #[test]
    fn a_clzero_loop_is_one_instruction() {
        // clzero; add rax, 64; cmp rax, rcx; jb -12
        let lo = [0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xc8, 0x72, 0xf4, 0xc3];
        assert_eq!(dec(&lo), Some((ClzeroLoop { bound: 1 }, 12)));
        // ... cmp rax, r14 (REX.W|REX.R, reg field 6)
        let hi = [0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x4c, 0x39, 0xf0, 0x72, 0xf4];
        assert_eq!(dec(&hi), Some((ClzeroLoop { bound: 14 }, 12)));
    }

    /// Anything else after a CLZERO leaves it a single CLZERO: another jump
    /// distance, a CMP against another register than rAX, another step, or a
    /// prefix in front.
    #[test]
    fn near_misses_of_the_loop_are_single_clzeros() {
        let base = [0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xc8, 0x72, 0xf4];
        let mut far = base;
        far[11] = 0xf0;
        let mut other_rm = base;
        other_rm[9] = 0xc9;
        let mut step = base;
        step[6] = 0x20;
        for code in [far, other_rm, step] {
            assert_eq!(dec(&code), Some((Clzero { addr32: false }, 3)), "{code:02x?}");
        }
        let mut prefixed = vec![0x2e];
        prefixed.extend_from_slice(&base);
        assert_eq!(dec(&prefixed), Some((Clzero { addr32: false }, 4)));
    }

    /// CLWB's length follows its memory operand: plain, with SIB, SIB with a
    /// 32-bit base, RIP-relative, and 8- and 32-bit displacements.
    #[test]
    fn clwb_takes_its_memory_operand_whole() {
        expect(&[
            // [rax]
            (&[0x66, 0x0f, 0xae, 0x30], Some((Clwb, 4))),
            // [rsp] needs a SIB byte.
            (&[0x66, 0x0f, 0xae, 0x34, 0x24], Some((Clwb, 5))),
            // SIB with no base: disp32.
            (&[0x66, 0x0f, 0xae, 0x34, 0x25, 1, 2, 3, 4], Some((Clwb, 9))),
            // RIP-relative.
            (&[0x66, 0x0f, 0xae, 0x35, 1, 2, 3, 4], Some((Clwb, 8))),
            // [rbx + disp8], [rbx + disp32].
            (&[0x66, 0x0f, 0xae, 0x73, 0x10], Some((Clwb, 5))),
            (&[0x66, 0x0f, 0xae, 0xb3, 1, 2, 3, 4], Some((Clwb, 8))),
            // With REX.B for r11: 66 41 0F AE 33.
            (&[0x66, 0x41, 0x0f, 0xae, 0x33], Some((Clwb, 5))),
        ]);
    }

    /// The same opcode bytes that are not CLWB: no 66, a register operand,
    /// another /digit, a repeat prefix, or an operand cut short.
    #[test]
    fn what_looks_like_clwb_and_is_not() {
        expect(&[
            (&[0x0f, 0xae, 0x30], None),
            (&[0x66, 0x0f, 0xae, 0xf0], None),
            (&[0x66, 0x0f, 0xae, 0x38], None),
            (&[0x66, 0xf3, 0x0f, 0xae, 0x30], None),
            (&[0x66, 0x0f, 0xae, 0xb3, 1, 2], None),
            (&[0x66, 0x0f, 0xae, 0x34], None),
        ]);
    }

    /// RDPID names a general register in r/m, REX.B reaching r8-r15; it needs
    /// F3, a register operand and /7.
    #[test]
    fn rdpid_names_its_register() {
        expect(&[
            // RDPID eax.
            (&[0xf3, 0x0f, 0xc7, 0xf8], Some((Rdpid { reg: 0 }, 4))),
            // RDPID r9 with REX.B: F3 41 0F C7 F9.
            (&[0xf3, 0x41, 0x0f, 0xc7, 0xf9], Some((Rdpid { reg: 9 }, 5))),
            (&[0x0f, 0xc7, 0xf8], None),
            (&[0xf3, 0x0f, 0xc7, 0x38], None),
            (&[0xf3, 0x0f, 0xc7, 0xf0], None),
        ]);
    }

    /// Prefixes count in the length, and a segment override, LOCK or REX in
    /// front changes nothing else. Of F2 and F3 the last counts; a REX byte
    /// counts only right before the opcode.
    #[test]
    fn prefixes_are_read_as_the_processor_reads_them() {
        let insertq = Some((insert(0, 1, imm(16, 16)), 7));
        expect(&[
            (&[0x2e, 0x0f, 0x01, 0xfc], Some((Clzero { addr32: false }, 4))),
            (&[0x48, 0x0f, 0x01, 0xfd], Some((Rdpru, 4))),
            (&[0x64, 0x66, 0x0f, 0xae, 0x30], Some((Clwb, 5))),
            (&[0xf2, 0xf3, 0x0f, 0xc7, 0xfa], Some((Rdpid { reg: 2 }, 5))),
            (&[0xf3, 0xf2, 0x0f, 0xc7, 0xfa], None),
            // REX.B then F3: the REX is ignored, the register is rdx.
            (&[0x41, 0xf3, 0x0f, 0xc7, 0xfa], Some((Rdpid { reg: 2 }, 5))),
            // F3 then REX.B: r10.
            (&[0xf3, 0x41, 0x0f, 0xc7, 0xfa], Some((Rdpid { reg: 10 }, 5))),
            // SSE4a prefix precedence as Zen 5 runs them: last of F2/F3 wins, 66 next to F2 ignored.
            (&[0x66, 0xf2, 0x0f, 0x78, 0xc1, 0x10, 0x10], insertq),
            (&[0xf2, 0x66, 0x0f, 0x78, 0xc1, 0x10, 0x10], insertq),
            (&[0xf3, 0xf2, 0x0f, 0x78, 0xc1, 0x10, 0x10], insertq),
            (&[0x67, 0xf2, 0x0f, 0x78, 0xc1, 0x10, 0x10], insertq),
            (&[0x41, 0xf2, 0x0f, 0x78, 0xc1, 0x10, 0x10], insertq),
            (&[0xf2, 0xf3, 0x0f, 0x78, 0xc1, 0x10, 0x10], None),
            (&[0xf3, 0x66, 0x0f, 0x78, 0xc1, 0x10, 0x10], None),
            (&[0x66, 0xf3, 0x0f, 0x78, 0xc0, 0x10, 0x10], None),
        ]);
    }

    /// SSE4a with its field in the two immediates: EXTRQ names its one
    /// register in r/m and needs /0; INSERTQ has the destination in reg and
    /// the source in r/m. REX reaches XMM8-15.
    #[test]
    fn sse4a_with_an_immediate_field() {
        expect(&[
            // EXTRQ xmm3, 8, 16: 66 0F 78 C3 08 10
            (&[0x66, 0x0f, 0x78, 0xc3, 0x08, 0x10], Some((extract(3, imm(8, 16)), 6))),
            // EXTRQ xmm12, 4, 2 with REX.B: 66 41 0F 78 C4 04 02
            (&[0x66, 0x41, 0x0f, 0x78, 0xc4, 0x04, 0x02], Some((extract(12, imm(4, 2)), 7))),
            // INSERTQ xmm2, xmm5, 12, 40: F2 0F 78 D5 0C 28
            (&[0xf2, 0x0f, 0x78, 0xd5, 0x0c, 0x28], Some((insert(2, 5, imm(12, 40)), 6))),
            // The immediate form with reg field 1 is not EXTRQ.
            (&[0x66, 0x0f, 0x78, 0xcb, 0x08, 0x10], None),
            // An immediate cut short.
            (&[0x66, 0x0f, 0x78, 0xc3, 0x08], None),
        ]);
    }

    /// SSE4a with its field in a register: the destination in reg, the
    /// register holding the field (for INSERTQ the source too) in r/m. REX
    /// reaches XMM8-15.
    #[test]
    fn sse4a_with_a_register_field() {
        expect(&[
            // EXTRQ xmm1, xmm7: 66 0F 79 CF
            (&[0x66, 0x0f, 0x79, 0xcf], Some((extract(1, Field::Reg(7)), 4))),
            // EXTRQ xmm9, xmm10 with REX.R and REX.B: 66 45 0F 79 CA
            (&[0x66, 0x45, 0x0f, 0x79, 0xca], Some((extract(9, Field::Reg(10)), 5))),
            // INSERTQ xmm0, xmm6: F2 0F 79 C6
            (&[0xf2, 0x0f, 0x79, 0xc6], Some((insert(0, 6, Field::Reg(6)), 4))),
            // INSERTQ xmm15, xmm8 with REX.R and REX.B: F2 45 0F 79 F8
            (&[0xf2, 0x45, 0x0f, 0x79, 0xf8], Some((insert(15, 8, Field::Reg(8)), 5))),
        ]);
    }

    /// Not SSE4a: no 66 (EXTRQ), F3 instead of F2, or a memory operand.
    #[test]
    fn sse4a_needs_its_prefix_and_registers() {
        expect(&[
            (&[0x0f, 0x79, 0xcf], None),
            (&[0xf3, 0x0f, 0x79, 0xc6], None),
            (&[0xf2, 0x0f, 0x79, 0x06], None),
        ]);
    }

    /// Bytes that are none of them, and code that ends early.
    #[test]
    fn other_code_is_not_decoded() {
        for code in [
            &[][..],
            &[0x90],
            &[0x0f],
            &[0x0f, 0x01],
            &[0x66],
            &[0xf3, 0x0f, 0xc7],
            &[0x0f, 0x01, 0xd0],
            &[0x0f, 0xa2],
        ] {
            assert_eq!(decode(code), None, "{code:02x?}");
        }
    }

    /// EXTRQ's field: shifted down from its index, as wide as its length,
    /// a length of 0 meaning 64; lengths and indexes taken mod 64.
    #[test]
    fn extrq_takes_the_field() {
        let v = 0x0123_4567_89ab_cdef_u64;
        assert_eq!(extrq(v, 8, 0), 0xef);
        assert_eq!(extrq(v, 8, 8), 0xcd);
        assert_eq!(extrq(v, 16, 48), 0x0123);
        assert_eq!(extrq(v, 4, 60), 0x0);
        assert_eq!(extrq(v, 0, 0), v);
        assert_eq!(extrq(v, 0, 4), v >> 4);
        assert_eq!(extrq(v, 64 + 8, 64 + 8), 0xcd);
    }

    /// INSERTQ's field: the source's low bits at the index, the rest of the
    /// destination kept; a length of 0 meaning 64.
    #[test]
    fn insertq_puts_the_field() {
        let d = 0xffff_ffff_ffff_ffff_u64;
        assert_eq!(insertq(d, 0, 8, 0), 0xffff_ffff_ffff_ff00);
        assert_eq!(insertq(d, 0x12, 8, 16), 0xffff_ffff_ff12_ffff);
        assert_eq!(insertq(0, 0xabcd, 4, 4), 0xd0);
        assert_eq!(insertq(0, 0x1234_5678_9abc_def0, 0, 0), 0x1234_5678_9abc_def0);
        // Bits of the source above the length are not taken.
        assert_eq!(insertq(0, 0xff, 4, 0), 0x0f);
        // A field that would run past bit 63 is cut there.
        assert_eq!(insertq(0, 0xff, 8, 60), 0xf000_0000_0000_0000);
    }

    /// The two agree: what INSERTQ puts, EXTRQ takes back.
    #[test]
    fn insertq_then_extrq_round_trips() {
        for (len, idx) in [(1, 0), (7, 3), (16, 40), (32, 32), (63, 1)] {
            let field = 0x5a5a_5a5a_5a5a_5a5a_u64 & ((1u64 << len) - 1);
            let put = insertq(0x1111_2222_3333_4444, field, len, idx);
            assert_eq!(extrq(put, len, idx), field, "len {len} idx {idx}");
        }
    }
}
