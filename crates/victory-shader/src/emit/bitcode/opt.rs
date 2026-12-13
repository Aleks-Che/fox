//! Clean-up of a finished module before it is written: the lowering emits
//! one instruction after another as the console code names them, and
//! nothing stands between it and the driver's compiler. Every pass here is
//! exact: the module computes the same values and has the same effects for
//! every input.
//!
//! - [`DEAD`]: instructions without an effect whose result nothing reads
//!   are left out (the lowering computes every dword of every register a
//!   console instruction writes; a guarded write reads the register's old
//!   value whether anything reads the new one or not).
//! - [`FOLD`]: integer arithmetic on constants is done here, and identities
//!   (`x + 0`, `x & -1`, a select between a value and itself, a cast there
//!   and back, a join of one value) give their operand. Float arithmetic is
//!   left alone: `x + 0.0` and `x * 1.0` are not `x` for every `x`.
//! - [`REUSE`]: an instruction without an effect whose operands are those
//!   of an earlier one that every path to it has run gives that one's
//!   result (a descriptor handle made again in each block, an index clamped
//!   again, a register read as a float again).
//! - [`FACTS`]: in the blocks only one side of a branch leads to, the
//!   branch's condition is that side's constant, and so is what the
//!   condition was made of (both terms of an `and` that held, the opposite
//!   comparison). The lowering branches on a lane's condition and then
//!   guards each instruction behind the branch with the same condition.
//! - [`LOADS`]: within a block, a read of the same place as an earlier read
//!   gives that one's result while no aliasing store, atomic, barrier or other
//!   call with an effect stands between them (another thread's unsynchronised
//!   store may fall between any two reads or before both: the title's code
//!   cannot tell which). Pointer roots distinguish thread-private (`space 0`),
//!   shared (`space 3`), constant tables, and DXIL resource memory so
//!   non-aliasing writes preserve unrelated reads, forward thread-private
//!   stores to loads, reuse consecutive shared reads, and drop overwritten
//!   dead local/shared stores within a block.
//! - [`LICM`]: pure, non-trapping loop-invariant instructions are hoisted out
//!   of natural loops to their dominating preheader (splitting a conditional
//!   entry edge lazily when needed).
//! - [`BARRIERS`]: redundant `dx.op.barrier(mode)` calls within a block are
//!   dropped when an earlier barrier covers all of their mode bits — either
//!   immediately across pure ALU, or between consecutive non-escaping LDS
//!   (`space 3`) read phases bounded by a covering group+TGSM barrier before
//!   and either a covering barrier or shader return after, with no intervening
//!   stores, atomics, resource/lane calls, or control-flow edges.
//! - [`INT_RANGE`]: unsigned integer upper-bound and low-zero-bit analysis
//!   eliminating provably redundant clamps (`umin`), overflow guards,
//!   alignment masks, and redundant integer extension/truncation chains.
//! - [`IDIOMS`]: exact DXIL idiom folding (bitfield extracts `ubfe`/`ibfe`,
//!   `countbits` lane-mask clamps, float join retyping, and pixel-quad
//!   derivative lowering in whole-quad blocks).
//!
//! Which passes run is `emit::shader_opt()` (`VICTORY_SHADER_OPT`), part of
//! the translation and so of the shader cache's key.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};

mod guarded_facts;

use super::{
    Attr, Bin, Cast, Const, Func, FxHashMap, FxHasher, Inst, MdDef, Module, Op, Term, Ty, TypeDef,
    V, for_each_operand, pred, successors,
};

/// Dead-code elimination.
pub const DEAD: u32 = 1;
/// Constants folded, identities and algebraic/bitwise/compare/select rules removed.
pub const FOLD: u32 = 2;
/// One instruction for one value.
pub const REUSE: u32 = 4;
/// What a branch taken says about its condition.
pub const FACTS: u32 = 8;
/// One read for one place within a block, thread-private store-to-load
/// forwarding, non-aliasing shared read reuse, overwritten dead store
/// elimination, and provably non-wrapping raw SRV load coalescing/narrowing.
pub const LOADS: u32 = 16;
/// Not a pass over the module: the lowering of a first-lane read in a
/// wave64 program run as two host waves skips the exchange that asks which
/// half has a lane where every lane is in EXEC (`lower.rs`,
/// `v_readfirstlane_b32`).
pub const FIRST: u32 = 32;
/// Not a pass over the module either: the lowering reads the dwords of one
/// console load (`s_buffer_load_dwordx2` to `x16` from an SRV, a
/// `global_load_dwordx2` to `x4`) by one call for every four of them, not
/// by a call each (`lower.rs`, `raw_dwords`). The same bytes are read.
/// From fxceless/victory-fork c36971b2. On an RX 7900 XTX it is worth nothing:
/// the yard's frame replayed turn by turn, dispatches and draws 18.47 -> 18.45
/// ms (12 loops) and 18.23 -> 18.16 (5 loops): the driver joins the loads.
pub const WIDE: u32 = 64;
/// Pure loop-invariant code motion to dominating loop preheaders.
pub const LICM: u32 = 128;
/// Redundant adjacent and read-after-read `dx.op.barrier(mode)` elimination within a block.
pub const BARRIERS: u32 = 256;
/// Integer range, alignment, overflow-guard, and cast-composition folding.
pub const INT_RANGE: u32 = 512;
/// Bitfield-extract (`ubfe`/`ibfe`), `countbits` lane-mask, float-join retyping,
/// and pixel-quad derivative folding.
pub const IDIOMS: u32 = 1024;
/// The passes over the module.
pub const MODULE: u32 =
    DEAD | FOLD | REUSE | FACTS | LOADS | LICM | BARRIERS | INT_RANGE | IDIOMS;
/// Every pass.
pub const ALL: u32 = MODULE | FIRST | WIDE;
/// The passes that run when nothing says which: every one but [`WIDE`],
/// which no card has shown a gain for yet (`VICTORY_SHADER_OPT=2047` asks
/// for it).
pub const DEFAULT: u32 = ALL & !WIDE;

/// What the instructions a module writes use, of the features a shader
/// declares by flag (the validator's "flags must match usage").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Usage {
    /// A wave or quad operation.
    pub wave_ops: bool,
    /// A rasterizer ordered view.
    pub rovs: bool,
    /// A 64-bit integer, as a result or an operand.
    pub int64: bool,
    /// A typed load of several components from a UAV.
    pub typed_uav_loads: bool,
    /// A handle from the view heap.
    pub heap_views: bool,
    /// A handle from the sampler heap.
    pub heap_samplers: bool,
    /// A 64-bit atomic.
    pub atomic64: bool,
}

/// What makes two instructions without an effect the same value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Bin(u8, V, V),
    Cast(u8, Ty, V),
    Cmp(u8, V, V),
    Select(V, V, V),
    Extract(V, u32),
    Call(u32, Vec<V>),
    Gep(Ty, V, Vec<V>),
    Load(V),
}

const EMPTY_SLOT: u32 = u32::MAX;

/// Result of looking up (and inserting on miss) an instruction in [`InstSet`].
///
/// Ported from VODKA v0.6.3 (GPL-3.0-or-later) and adapted to VIctory's
/// canonical comparisons and AMD RDNA4 `getDimensions` guard.
#[derive(Debug)]
enum Lookup {
    /// Identical earlier instruction already present in the set.
    Hit(V),
    /// Newly inserted with this hash (pass `(hash, inst_idx)` to [`InstSet::remove`]).
    Inserted(u64),
    /// Instruction kind is not value-numbered.
    Unkeyable,
}

/// Read-only view of a [`Module`]'s tables for zero-allocation value-numbering
/// hashing and equality in [`InstSet`].
struct KeyCtx<'a> {
    insts: &'a [Inst],
    types: &'a [TypeDef],
    funcs: &'a [Func],
    consts: &'a [(Ty, Const)],
    amd: bool,
}

impl KeyCtx<'_> {
    #[inline]
    fn bin_commutes(&self, op: Bin, ty: Ty) -> bool {
        // Integer sums, products and bit operations whichever way round; float
        // ones as written (NaN payload selection depends on operand order).
        matches!(op, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
            && matches!(self.types[ty.0 as usize], TypeDef::Int(_))
    }

    #[inline]
    fn call_commutes(&self, f: u32, args: &[V]) -> bool {
        if args.len() < 3 {
            return false;
        }
        let opcode = match args[0] {
            V::Const(i) => match self.consts[i as usize].1 {
                Const::Int(x) => Some(x),
                _ => None,
            },
            _ => None,
        };
        let name = self.funcs[f as usize].name.as_str();
        matches!(
            (name, args.len(), opcode),
            ("dx.op.binary.i32", 3, Some(37..=40)) | ("dx.op.tertiary.i32", 4, Some(48 | 49))
        )
    }

    #[inline]
    fn is_unkeyable_call(&self, f: u32) -> bool {
        // A size query stays where the lowering put it on an AMD host: AMD's
        // D3D12 compiler (RDNA4) crashes making the pipeline of some compute
        // programs when one `getDimensions` serves the uses of another below it.
        self.amd && self.funcs[f as usize].name == "dx.op.getDimensions"
    }
}

/// Open-addressed hash set of instruction indices (`u32`) keyed by structural
/// value-numbering equality over `insts` and `types`, with backward-shift
/// deletion (zero tombstones, zero `Key`/`Vec<V>` heap allocations).
#[derive(Default)]
struct InstSet {
    slots: Vec<(u64, u32)>,
    len: usize,
}

#[inline]
fn inst_key_hash(ctx: &KeyCtx<'_>, i: u32) -> Option<u64> {
    let inst = &ctx.insts[i as usize];
    let mut h = FxHasher::default();
    match &inst.op {
        Op::Bin(op, a, b) => {
            let commutes = ctx.bin_commutes(*op, inst.ty);
            let (a, b) = if commutes && b < a { (*b, *a) } else { (*a, *b) };
            h.add(0);
            h.add(u64::from(*op as u8));
            a.hash(&mut h);
            b.hash(&mut h);
        }
        Op::Cast(op, v) => {
            h.add(1);
            h.add(u64::from(*op as u8));
            h.add(u64::from(inst.ty.0));
            v.hash(&mut h);
        }
        Op::Cmp(p, a, b) => {
            let (cp, ca, cb) = canonical_cmp(*p, *a, *b);
            h.add(2);
            h.add(u64::from(cp));
            ca.hash(&mut h);
            cb.hash(&mut h);
        }
        Op::Select(c, t, f) => {
            h.add(3);
            c.hash(&mut h);
            t.hash(&mut h);
            f.hash(&mut h);
        }
        Op::Extract(a, n) => {
            h.add(4);
            a.hash(&mut h);
            h.add(u64::from(*n));
        }
        Op::Call(f, args) => {
            if ctx.is_unkeyable_call(*f) {
                return None;
            }
            h.add(5);
            h.add(u64::from(*f));
            h.add(args.len() as u64);
            if ctx.call_commutes(*f, args) && args[2] < args[1] {
                args[0].hash(&mut h);
                args[2].hash(&mut h);
                args[1].hash(&mut h);
                for a in &args[3..] {
                    a.hash(&mut h);
                }
            } else {
                for a in args {
                    a.hash(&mut h);
                }
            }
        }
        Op::Gep(ty, p, idx) => {
            h.add(6);
            h.add(u64::from(ty.0));
            p.hash(&mut h);
            h.add(idx.len() as u64);
            for x in idx {
                x.hash(&mut h);
            }
        }
        Op::Load(p) => {
            h.add(7);
            p.hash(&mut h);
        }
        _ => return None,
    }
    Some(h.finish())
}

#[inline]
fn inst_key_eq(ctx: &KeyCtx<'_>, a_idx: u32, b_idx: u32) -> bool {
    let ia = &ctx.insts[a_idx as usize];
    let ib = &ctx.insts[b_idx as usize];
    match (&ia.op, &ib.op) {
        (Op::Bin(op1, x1, y1), Op::Bin(op2, x2, y2)) => {
            if op1 != op2 {
                return false;
            }
            let c1 = ctx.bin_commutes(*op1, ia.ty);
            let c2 = ctx.bin_commutes(*op2, ib.ty);
            let (x1, y1) = if c1 && y1 < x1 { (*y1, *x1) } else { (*x1, *y1) };
            let (x2, y2) = if c2 && y2 < x2 { (*y2, *x2) } else { (*x2, *y2) };
            x1 == x2 && y1 == y2
        }
        (Op::Cast(op1, v1), Op::Cast(op2, v2)) => op1 == op2 && ia.ty == ib.ty && v1 == v2,
        (Op::Cmp(p1, x1, y1), Op::Cmp(p2, x2, y2)) => {
            canonical_cmp(*p1, *x1, *y1) == canonical_cmp(*p2, *x2, *y2)
        }
        (Op::Select(c1, t1, f1), Op::Select(c2, t2, f2)) => c1 == c2 && t1 == t2 && f1 == f2,
        (Op::Extract(x1, n1), Op::Extract(x2, n2)) => x1 == x2 && n1 == n2,
        (Op::Call(f1, args1), Op::Call(f2, args2)) => {
            if f1 != f2 || args1.len() != args2.len() {
                return false;
            }
            if ctx.call_commutes(*f1, args1) {
                let (a1, b1) = if args1[2] < args1[1] {
                    (args1[2], args1[1])
                } else {
                    (args1[1], args1[2])
                };
                let (a2, b2) = if args2[2] < args2[1] {
                    (args2[2], args2[1])
                } else {
                    (args2[1], args2[2])
                };
                args1[0] == args2[0] && a1 == a2 && b1 == b2 && args1[3..] == args2[3..]
            } else {
                args1 == args2
            }
        }
        (Op::Gep(ty1, p1, idx1), Op::Gep(ty2, p2, idx2)) => {
            ty1 == ty2 && p1 == p2 && idx1 == idx2
        }
        (Op::Load(p1), Op::Load(p2)) => p1 == p2,
        _ => false,
    }
}

impl InstSet {
    fn grow(&mut self) {
        let new_cap = (self.slots.len() * 2).max(16);
        let mask = new_cap - 1;
        let mut next = vec![(0u64, EMPTY_SLOT); new_cap];
        for &(h, cur) in &self.slots {
            if cur == EMPTY_SLOT {
                continue;
            }
            let mut idx = (h as usize) & mask;
            while next[idx].1 != EMPTY_SLOT {
                idx = (idx + 1) & mask;
            }
            next[idx] = (h, cur);
        }
        self.slots = next;
    }

    fn get_or_insert(&mut self, ctx: &KeyCtx<'_>, i: u32) -> Lookup {
        let Some(hash) = inst_key_hash(ctx, i) else {
            return Lookup::Unkeyable;
        };
        if !self.slots.is_empty() {
            let mask = self.slots.len() - 1;
            let mut idx = (hash as usize) & mask;
            loop {
                let (h, cur) = self.slots[idx];
                if cur == EMPTY_SLOT {
                    if (self.len + 1) * 10 < self.slots.len() * 7 {
                        self.slots[idx] = (hash, i);
                        self.len += 1;
                        return Lookup::Inserted(hash);
                    }
                    break;
                }
                if h == hash && inst_key_eq(ctx, cur, i) {
                    return Lookup::Hit(V::Inst(cur));
                }
                idx = (idx + 1) & mask;
            }
        }
        self.grow();
        let mask = self.slots.len() - 1;
        let mut idx = (hash as usize) & mask;
        while self.slots[idx].1 != EMPTY_SLOT {
            idx = (idx + 1) & mask;
        }
        self.slots[idx] = (hash, i);
        self.len += 1;
        Lookup::Inserted(hash)
    }

    /// Read-only lookup for an already-computed commutative integer `Bin(op, a, b)`.
    fn find_comm_int_bin(&self, ctx: &KeyCtx<'_>, op: Bin, a: V, b: V) -> Option<V> {
        if self.slots.is_empty() {
            return None;
        }
        let (a, b) = if b < a { (b, a) } else { (a, b) };
        let mut h = FxHasher::default();
        h.add(0);
        h.add(u64::from(op as u8));
        a.hash(&mut h);
        b.hash(&mut h);
        let hash = h.finish();
        let mask = self.slots.len() - 1;
        let mut idx = (hash as usize) & mask;
        loop {
            let (sh, cur) = self.slots[idx];
            if cur == EMPTY_SLOT {
                return None;
            }
            if sh == hash {
                let inst = &ctx.insts[cur as usize];
                if let Op::Bin(iop, x, y) = inst.op
                    && iop == op
                    && ctx.bin_commutes(iop, inst.ty)
                {
                    let (x, y) = if y < x { (y, x) } else { (x, y) };
                    if x == a && y == b {
                        return Some(V::Inst(cur));
                    }
                }
            }
            idx = (idx + 1) & mask;
        }
    }

    fn remove(&mut self, hash: u64, i: u32) {
        if self.slots.is_empty() {
            return;
        }
        let mask = self.slots.len() - 1;
        let mut idx = (hash as usize) & mask;
        loop {
            let cur = self.slots[idx].1;
            debug_assert_ne!(cur, EMPTY_SLOT, "InstSet::remove of absent entry");
            if cur == EMPTY_SLOT {
                return;
            }
            if cur == i {
                break;
            }
            idx = (idx + 1) & mask;
        }
        let mut hole = idx;
        let mut next = (hole + 1) & mask;
        loop {
            let (h, cur) = self.slots[next];
            if cur == EMPTY_SLOT {
                break;
            }
            let ideal = (h as usize) & mask;
            let dist_hole = hole.wrapping_sub(ideal) & mask;
            let dist_next = next.wrapping_sub(ideal) & mask;
            if dist_hole < dist_next {
                self.slots[hole] = (h, cur);
                hole = next;
            }
            next = (next + 1) & mask;
        }
        self.slots[hole] = (0, EMPTY_SLOT);
        self.len -= 1;
    }

    #[inline]
    fn clear(&mut self) {
        if self.len > 0 {
            self.slots.fill((0, EMPTY_SLOT));
            self.len = 0;
        }
    }
}

/// The blocks reached from the entry, each after the blocks that dominate
/// it, and each block's children in the dominator tree.
struct Tree {
    order: Vec<usize>,
    children: Vec<Vec<usize>>,
    /// Per block: the reached blocks that branch to it, once per edge.
    preds: Vec<Vec<usize>>,
    /// Immediate dominator per block (`usize::MAX` if unreachable; `0` for entry).
    idom: Vec<usize>,
}

/// Whether block `a` dominates block `b` in the dominator tree `idom`.
fn dominates(idom: &[usize], a: usize, b: usize) -> bool {
    if a >= idom.len() || b >= idom.len() || idom[a] == usize::MAX || idom[b] == usize::MAX {
        return false;
    }
    let mut cur = b;
    loop {
        if cur == a {
            return true;
        }
        if cur == 0 {
            return false;
        }
        cur = idom[cur];
    }
}

/// The comparison that holds exactly when `p` does not (floats 0-15,
/// integers 32-41).
fn opposite(p: u8) -> u8 {
    match p {
        0..=15 => 15 - p,
        pred::EQ => pred::NE,
        pred::NE => pred::EQ,
        pred::IUGT => pred::IULE,
        pred::IULE => pred::IUGT,
        pred::IUGE => pred::IULT,
        pred::IULT => pred::IUGE,
        pred::SGT => pred::SLE,
        pred::SLE => pred::SGT,
        pred::SGE => pred::SLT,
        _ => pred::SGE,
    }
}

/// Canonical `(pred, a, b)` for comparison equivalence: symmetric predicates
/// order operands `a <= b`, and greater-than predicates flip to less-than by
/// swapping `(a, b)`. Preserves IEEE-754 NaN semantics for every float
/// predicate (ordered stays ordered, unordered stays unordered).
fn canonical_cmp(p: u8, a: V, b: V) -> (u8, V, V) {
    match p {
        pred::EQ
        | pred::NE
        | pred::OEQ
        | pred::UEQ
        | pred::ONE
        | pred::UNE
        | pred::ORD
        | pred::UNO => {
            if b < a {
                (p, b, a)
            } else {
                (p, a, b)
            }
        }
        pred::IUGT => (pred::IULT, b, a),
        pred::IUGE => (pred::IULE, b, a),
        pred::SGT => (pred::SLT, b, a),
        pred::SGE => (pred::SLE, b, a),
        pred::OGT => (pred::OLT, b, a),
        pred::OGE => (pred::OLE, b, a),
        pred::UGT => (pred::ULT, b, a),
        pred::UGE => (pred::ULE, b, a),
        _ => (p, a, b),
    }
}

/// Memory domain for a pointer traced through GEP chains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum PtrRoot {
    /// Immutable constant global (`init.is_some()`).
    ConstGlobal(u32),
    /// Non-escaping thread-private global (`space == 0`, `init.is_none()`).
    PrivateGlobal(u32),
    /// Non-escaping thread-group shared global (`space == 3`, LDS).
    SharedGlobal(u32),
    /// Escaped global or non-global pointer.
    Unknown,
}

/// Constant canonical scalar-leaf vs dynamic GEP path from a [`PtrRoot`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum PtrPath {
    /// Canonical in-bounds root-to-scalar-leaf path with its exact leaf type.
    Const(Ty, Vec<u64>),
    Dynamic,
}

/// Fine-grained classification of `Effect::Writes` `dx.op.*` calls for
/// non-aliasing tracking and barrier elimination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteKind {
    /// Stage output sinks (`storeOutput*`, `emitIndices`, etc.): never alias
    /// buffers, textures, LDS, private memory, or wave lanes.
    OutputOnly,
    /// Resource buffer/texture stores and atomics: invalidate DXIL resource
    /// reads, never alias LDS, non-escaping private memory, or wave lanes.
    ResourceMemory,
    /// `dx.op.barrier`: synchronises shared/UAV memory according to mode bits;
    /// never aliases non-escaping thread-private memory.
    Barrier,
    /// `dx.op.discard` or any unrecognised side-effecting call.
    All,
}

fn write_kind(f: &Func) -> WriteKind {
    let name = f.name.strip_prefix("dx.op.").unwrap_or(&f.name);
    if name == "barrier" {
        WriteKind::Barrier
    } else if name.starts_with("storeOutput")
        || name.starts_with("storeVertexOutput")
        || name.starts_with("storePrimitiveOutput")
        || matches!(
            name,
            "emitIndices" | "setMeshOutputCounts" | "emitStream" | "cutStream"
        )
    {
        WriteKind::OutputOnly
    } else if name.starts_with("bufferStore")
        || name.starts_with("rawBufferStore")
        || name.starts_with("textureStore")
        || name.starts_with("atomicBinOp")
        || name.starts_with("atomicCompareExchange")
    {
        WriteKind::ResourceMemory
    } else {
        WriteKind::All
    }
}

/// Tracked values of non-escaping thread-private globals (`space == 0`).
#[derive(Default, Clone)]
struct PrivateVals {
    const_vals: HashMap<(u32, Vec<u64>), V>,
    dyn_vals: HashMap<(u32, V, Ty), V>,
}

/// Intra-block `dx.op.barrier` tracking for [`BARRIERS`]: eliminates both
/// immediately adjacent covered barriers and read-after-read barriers between
/// non-escaping LDS (`space == 3`) loads when bounded on the left by a covering
/// group+TGSM barrier (`mode & 9 == 9`) and on the right by either a covering
/// group+TGSM barrier or `Term::Ret` (when `mid_mode` has no UAV fence bits),
/// with no intervening stores, atomics, resource/wave calls, or branches.
#[derive(Default)]
struct BarrierState {
    /// Mode of the last barrier when no memory or lane op has run since it.
    adj: Option<u64>,
    rar: RarState,
}

#[derive(Default, Clone, Copy)]
enum RarState {
    #[default]
    None,
    /// Saw `B_anchor(anchor_mode)` with `(anchor_mode & 9) == 9`.
    AfterAnchor {
        anchor_mode: u64,
        saw_lds_load: bool,
    },
    /// Saw `B_anchor -> [>=1 LDS load] -> B_mid(mid_mode)` at `kept[mid_pos]`.
    AfterMid {
        anchor_mode: u64,
        mid_mode: u64,
        mid_pos: usize,
        saw_lds_load: bool,
    },
    /// Saw `B_anchor -> [>=1 LDS load] -> B_mid -> [>=1 LDS load]` where
    /// `(mid_mode & 1) != 0` and `mid_mode` has no UAV fence bits, followed
    /// only by non-atomic UAV or stage-output stores; drops `B_mid` if the
    /// block terminates in `Term::Ret`.
    TailBeforeRet {
        mid_pos: usize,
    },
}

impl BarrierState {
    fn reset(&mut self) {
        self.adj = None;
        self.rar = RarState::None;
    }

    fn on_load(&mut self, root: PtrRoot) {
        self.adj = None;
        match root {
            PtrRoot::ConstGlobal(_) | PtrRoot::PrivateGlobal(_) => {}
            PtrRoot::SharedGlobal(_) => match &mut self.rar {
                RarState::AfterAnchor { saw_lds_load, .. }
                | RarState::AfterMid { saw_lds_load, .. } => *saw_lds_load = true,
                RarState::TailBeforeRet { .. } | RarState::None => {}
            },
            PtrRoot::Unknown => self.rar = RarState::None,
        }
    }

    fn on_non_lds_sink_store(&mut self) {
        self.adj = None;
        self.rar = match self.rar {
            RarState::AfterMid {
                mid_mode,
                mid_pos,
                saw_lds_load: true,
                ..
            } if (mid_mode & 1) != 0 && mid_mode & !(1 | 8) == 0 => {
                RarState::TailBeforeRet { mid_pos }
            }
            RarState::TailBeforeRet { mid_pos } => RarState::TailBeforeRet { mid_pos },
            _ => RarState::None,
        };
    }
}

/// A natural loop detected via the dominator tree.
struct NaturalLoop {
    header: usize,
    in_loop: Vec<bool>,
    size: usize,
}

/// What holds in the block being walked: values that are a known bit there,
/// and comparisons (by their operands) with a known outcome.
#[derive(Default)]
struct Facts {
    bits: HashMap<V, bool>,
    compares: HashMap<(u8, V, V), bool>,
}

/// The facts a block added, to forget when its part of the tree is done.
#[derive(Default)]
struct Learned {
    bits: Vec<V>,
    compares: Vec<(u8, V, V)>,
}

fn mask(bits: u32) -> u64 {
    if bits >= 64 { !0 } else { (1 << bits) - 1 }
}

/// `x` of `bits` bits as a signed number.
fn signed(bits: u32, x: u64) -> i64 {
    if bits < 64 && x >> (bits - 1) & 1 != 0 {
        (x | !mask(bits)) as i64
    } else {
        x as i64
    }
}

/// What `v` stands for after the replacements so far.
fn resolve(repl: &[Option<V>], mut v: V) -> V {
    while let V::Inst(i) = v {
        match repl[i as usize] {
            Some(r) => v = r,
            None => break,
        }
    }
    v
}

/// Replaces every value `op` reads by `f` of it.
fn map_operands(op: &mut Op, mut f: impl FnMut(V) -> V) {
    match op {
        Op::Bin(_, a, b) | Op::Cmp(_, a, b) | Op::Store(a, b) | Op::AtomicRmw(_, a, b) => {
            *a = f(*a);
            *b = f(*b);
        }
        Op::Cast(_, v) | Op::Extract(v, _) | Op::Load(v) | Op::VolatileLoad(v) => *v = f(*v),
        Op::Select(a, b, c) | Op::CmpXchg(a, b, c) => {
            *a = f(*a);
            *b = f(*b);
            *c = f(*c);
        }
        Op::Call(_, args) => args.iter_mut().for_each(|a| *a = f(*a)),
        Op::Phi(inc) => inc.iter_mut().for_each(|x| x.0 = f(x.0)),
        Op::Gep(_, p, idx) => {
            *p = f(*p);
            idx.iter_mut().for_each(|i| *i = f(*i));
        }
    }
}

/// What a call does besides returning its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Effect {
    /// Nothing, and the result depends on the arguments alone for the whole
    /// run of the shader (arithmetic, handles, inputs, constant buffers,
    /// resource sizes).
    Pure,
    /// Nothing, but the result depends on memory a store may change
    /// (buffer and texture reads).
    Reads,
    /// Nothing, but the result depends on which lanes run the instruction
    /// (wave and quad operations).
    Lanes,
    /// Stores, atomics, barriers, outputs, discards: always kept.
    Writes,
}

pub(super) fn effect(f: &Func) -> Effect {
    let name = f.name.strip_prefix("dx.op.").unwrap_or(&f.name);
    match f.attr {
        Some(Attr::ReadNone) if name.starts_with("deriv") => Effect::Lanes,
        Some(Attr::ReadNone) => Effect::Pure,
        // A shader cannot write a constant buffer or resize a resource.
        Some(Attr::ReadOnly)
            if name.starts_with("cbufferLoadLegacy") || name.starts_with("getDimensions") =>
        {
            Effect::Pure
        }
        Some(Attr::ReadOnly) if name.starts_with("wave") || name.starts_with("quad") => {
            Effect::Lanes
        }
        Some(Attr::ReadOnly) => Effect::Reads,
        // Declared with the attribute of calls that have effects, and have
        // none: they read the other lanes' values.
        _ if name.starts_with("wave") || name.starts_with("quad") || name.starts_with("deriv") => {
            Effect::Lanes
        }
        _ => Effect::Writes,
    }
}

impl Module {
    /// Runs the clean-up passes named in `passes` ([`ALL`]: every one).
    pub(crate) fn optimise(&mut self, passes: u32) {
        if passes & (MODULE & !DEAD) != 0 {
            // Values merged in one round can make two joins the same in
            // the next (a loop's registers that only go round), a branch
            // that goes one way leaves blocks with one way in, and LICM /
            // handle hoisting expose values to REUSE/FOLD outside loops
            // and branches.
            for _ in 0..6 {
                let mut changed = false;
                if passes & (FOLD | REUSE | FACTS | LOADS | BARRIERS | INT_RANGE | IDIOMS) != 0 {
                    changed |= self.merge(passes);
                }
                if passes & FOLD != 0 {
                    changed |= self.simplify_select_trees();
                    changed |= self.simplify_guarded_uses();
                    changed |= self.prune();
                    let reached = if passes & DEAD != 0 {
                        // Drop dead ALU and unread phis first so dead diamonds
                        // become empty trampolines for `simplify_cfg`.
                        Some(self.drop_dead_insts())
                    } else {
                        None
                    };
                    changed |= self.simplify_cfg(reached);
                    changed |= self.fold_uniform_wave_reads();
                    changed |= self.collapse_invariant_wave_waterfalls();
                }
                if passes & LICM != 0 {
                    changed |= self.licm();
                }
                if passes & REUSE != 0 {
                    changed |= self.hoist_heap_handles();
                }
                if !changed {
                    break;
                }
            }
        }
        let mut post_changed = false;
        if passes & (FOLD | DEAD) == (FOLD | DEAD)
            && !self.blocks.is_empty()
            && self.fold_simple_diamonds()
        {
            self.simplify_cfg(None);
            post_changed = true;
        }
        if passes & (IDIOMS | DEAD) == (IDIOMS | DEAD) {
            post_changed |= self.retype_float_joins();
            if !self.whole_quad.is_empty() {
                post_changed |= self.fold_quad_derivatives();
            }
        }
        if self.allow_fmad_contract && passes & (FOLD | DEAD) == (FOLD | DEAD) {
            post_changed |= self.contract_non_strict_fmad();
        }
        if passes & LOADS != 0 {
            post_changed |= self.coalesce_raw_loads();
        }
        if post_changed && passes & (FOLD | REUSE | LOADS | BARRIERS | INT_RANGE | IDIOMS) != 0 {
            // Retyping, diamond folding, and load coalescing can expose
            // follow-up folds, CSE matches, and barrier coalescing.
            self.merge(passes & (FOLD | REUSE | LOADS | BARRIERS | INT_RANGE | IDIOMS));
        }
        if passes & DEAD != 0 {
            self.drop_dead_insts();
        }
        if passes & (LOADS | DEAD) == (LOADS | DEAD) {
            self.narrow_raw_loads();
        }
        if passes & DEAD != 0 {
            self.drop_dead();
        } else if passes & (FOLD | INT_RANGE | LOADS | IDIOMS) != 0 {
            // Folding/idioms can remove the last call to an intrinsic; its
            // unused declaration is invalid even when instruction DCE is off.
            self.drop_unused_functions();
        }
    }

    /// Per function: what a call of it does.
    pub(super) fn effects(&self) -> Vec<Effect> {
        self.funcs.iter().map(effect).collect()
    }

    /// The blocks reached from the entry.
    pub(super) fn reached(&self) -> Vec<bool> {
        let mut seen = vec![false; self.blocks.len()];
        if self.blocks.is_empty() {
            return seen;
        }
        let mut stack = vec![0usize];
        seen[0] = true;
        while let Some(b) = stack.pop() {
            for &s in successors(self.blocks[b].term).iter() {
                if !seen[s] {
                    seen[s] = true;
                    stack.push(s);
                }
            }
        }
        seen
    }

    fn dominator_tree(&self) -> Tree {
        let n = self.blocks.len();
        let succs = |b: usize| successors(self.blocks[b].term);
        // Reverse postorder, as `write` lays the blocks out.
        let mut seen = vec![false; n];
        let mut post = Vec::new();
        let mut stack = vec![(0usize, 0usize)];
        seen[0] = true;
        while let Some(top) = stack.last_mut() {
            let (b, k) = *top;
            top.1 += 1;
            match succs(b).get(k) {
                Some(&s) if !seen[s] => {
                    seen[s] = true;
                    stack.push((s, 0));
                }
                Some(_) => {}
                None => {
                    post.push(b);
                    stack.pop();
                }
            }
        }
        post.reverse();
        let order = post;
        let mut number = vec![usize::MAX; n];
        for (k, &b) in order.iter().enumerate() {
            number[b] = k;
        }
        let mut preds = vec![Vec::new(); n];
        for &b in &order {
            for &s in succs(b).iter() {
                preds[s].push(b);
            }
        }
        // Immediate dominators (Cooper, Harvey and Kennedy's iteration).
        let mut idom = vec![usize::MAX; n];
        idom[0] = 0;
        let mut changed = true;
        while changed {
            changed = false;
            for &b in &order[1..] {
                let mut new = usize::MAX;
                for &p in &preds[b] {
                    if idom[p] == usize::MAX {
                        continue;
                    }
                    if new == usize::MAX {
                        new = p;
                        continue;
                    }
                    let (mut x, mut y) = (p, new);
                    while x != y {
                        while number[x] > number[y] {
                            x = idom[x];
                        }
                        while number[y] > number[x] {
                            y = idom[y];
                        }
                    }
                    new = x;
                }
                if idom[b] != new {
                    idom[b] = new;
                    changed = true;
                }
            }
        }
        let mut children = vec![Vec::new(); n];
        for &b in &order[1..] {
            children[idom[b]].push(b);
        }
        Tree {
            order,
            children,
            preds,
            idom,
        }
    }

    /// Notes that `v` (an i1) is `holds` in the block being walked, and what
    /// follows from it for the values `v` was made of.
    fn learn(
        &self,
        repl: &[Option<V>],
        v: V,
        holds: bool,
        facts: &mut Facts,
        learned: &mut Learned,
        depth: u32,
    ) {
        let v = resolve(repl, v);
        let V::Inst(i) = v else { return };
        if facts.bits.contains_key(&v) {
            return;
        }
        facts.bits.insert(v, holds);
        learned.bits.push(v);
        if depth == 0 {
            return;
        }
        match self.insts[i as usize].op {
            // Both terms of an `and` that holds hold; neither of an `or`
            // that does not.
            Op::Bin(Bin::And, a, b) if holds => {
                self.learn(repl, a, true, facts, learned, depth - 1);
                self.learn(repl, b, true, facts, learned, depth - 1);
            }
            Op::Bin(Bin::Or, a, b) if !holds => {
                self.learn(repl, a, false, facts, learned, depth - 1);
                self.learn(repl, b, false, facts, learned, depth - 1);
            }
            Op::Bin(Bin::Xor, a, b) => {
                let (a, b) = (resolve(repl, a), resolve(repl, b));
                let (x, k) = match (self.int_k(a), self.int_k(b)) {
                    (None, Some((1, k))) => (a, k),
                    (Some((1, k)), None) => (b, k),
                    _ => return,
                };
                self.learn(repl, x, holds != (k != 0), facts, learned, depth - 1);
            }
            // The comparison itself and its opposite, both canonicalised so
            // flipped operands (`b > a` vs `a < b`) hit the same entry.
            Op::Cmp(p, a, b) => {
                let (a, b) = (resolve(repl, a), resolve(repl, b));
                for (key, val) in [
                    (canonical_cmp(p, a, b), holds),
                    (canonical_cmp(opposite(p), a, b), !holds),
                ] {
                    if let std::collections::hash_map::Entry::Vacant(e) =
                        facts.compares.entry(key)
                    {
                        e.insert(val);
                        learned.compares.push(key);
                    }
                }
            }
            _ => {}
        }
    }

    fn int_bits(&self, ty: Ty) -> Option<u32> {
        match self.types.get(ty.0 as usize)? {
            TypeDef::Int(bits) => Some(*bits),
            _ => None,
        }
    }

    /// An integer constant's width and value (the bits of that width).
    pub(crate) fn int_k(&self, v: V) -> Option<(u32, u64)> {
        let V::Const(i) = v else { return None };
        let (ty, Const::Int(x)) = self.consts.get(i as usize)? else {
            return None;
        };
        let bits = self.int_bits(*ty)?;
        Some((bits, *x as u64 & mask(bits)))
    }

    /// The bits of a 32-bit float that is a constant, given as one or as a
    /// cast of an integer constant.
    pub(crate) fn float_k(&self, v: V) -> Option<f32> {
        let (v, cast) = match v {
            V::Inst(i) => match self.insts.get(i as usize)?.op {
                Op::Cast(Cast::Bitcast, x) => (x, true),
                _ => return None,
            },
            _ => (v, false),
        };
        let V::Const(i) = v else { return None };
        match &self.consts.get(i as usize)?.1 {
            Const::Float(bits) if !cast => Some(f32::from_bits(*bits)),
            Const::Int(_) if cast => {
                let (bits, x) = self.int_k(v)?;
                (bits == 32).then_some(f32::from_bits(x as u32))
            }
            _ => None,
        }
    }

    /// For a float that is a number and not an infinity whatever the program
    /// reads: a power of two its magnitude does not pass.
    pub(crate) fn bounded(&self, v: V, depth: u32) -> Option<f32> {
        if let Some(k) = self.float_k(v) {
            return k.is_finite().then(|| k.abs().max(1e-30).log2().ceil());
        }
        let V::Inst(i) = v else { return None };
        let depth = depth.checked_sub(1)?;
        let of = |v: V| self.bounded(v, depth);
        // (A power that overflows, or might with rounding, is no bound.)
        let held = |b: f32| (b < 126.0).then_some(b);
        match &self.insts[i as usize].op {
            Op::Cast(Cast::UiToFp | Cast::SiToFp, _) => Some(32.0),
            Op::Cast(Cast::Bitcast, x) => match *x {
                V::Inst(j) => match self.insts[j as usize].op {
                    Op::Cast(Cast::Bitcast, y) if self.type_of(y) == self.type_of(v) => of(y),
                    _ => None,
                },
                _ => None,
            },
            Op::Bin(Bin::Mul, a, b) => held(of(*a)? + of(*b)?),
            Op::Bin(Bin::Add | Bin::Sub, a, b) => held(of(*a)?.max(of(*b)?) + 1.0),
            Op::Select(_, a, b) => Some(of(*a)?.max(of(*b)?)),
            Op::Call(_, args) => {
                let (_, code) = self.int_k(*args.first()?)?;
                match (code, &args[1..]) {
                    // Saturated, a fraction, a cosine or sine (of a number).
                    (7, [_]) => Some(0.0),
                    (6, [x]) => of(*x),
                    (22 | 12 | 13, [x]) => of(*x).map(|_| 0.0),
                    (26..=29, [x]) => held(of(*x)? + 1.0),
                    // Of two numbers; or one of them the other way round: the
                    // minimum (36) of a constant and a maximum of another.
                    (35 | 36, [a, b]) => match (of(*a), of(*b)) {
                        (Some(x), Some(y)) => Some(x.max(y)),
                        _ => {
                            let other = if code == 35 { 36 } else { 35 };
                            let (inner, k) = if self.float_k(*b).is_some() { (*a, *b) } else { (*b, *a) };
                            let k = self.float_k(k).and_then(|_| of(k))?;
                            let V::Inst(j) = inner else { return None };
                            let Op::Call(_, inner) = &self.insts[j as usize].op else { return None };
                            let (_, code) = self.int_k(*inner.first()?)?;
                            let low = inner[1..].iter().find(|x| self.float_k(**x).is_some())?;
                            (code == other).then_some(())?;
                            Some(k.max(of(*low)?))
                        }
                    },
                    (46, [a, b, c]) => held((of(*a)? + of(*b)?).max(of(*c)?) + 1.0),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// The constant `x` of the integer type `ty`, kept sign-extended as
    /// [`Module::i32`] and [`Module::bool`] keep theirs.
    fn k(&mut self, ty: Ty, bits: u32, x: u64) -> V {
        self.int_const(ty, signed(bits, x & mask(bits)))
    }

    /// If `v` is `xor(x, true)` or `xor(true, x)` on `i1`, returns `Some(x)`.
    fn is_bool_not(&self, v: V) -> Option<V> {
        let V::Inst(j) = v else { return None };
        let inst = &self.insts[j as usize];
        if self.int_bits(inst.ty) != Some(1) {
            return None;
        }
        let Op::Bin(Bin::Xor, a, b) = inst.op else {
            return None;
        };
        match (self.int_k(a), self.int_k(b)) {
            (None, Some((1, 1))) => Some(a),
            (Some((1, 1)), None) => Some(b),
            _ => None,
        }
    }

    /// Simplifies `xor(x, true)` for an `i1` instruction `i`: returns a direct
    /// replacement value when possible, or rewrites `self.insts[i].op` in place
    /// to an inverted comparison or `xor(x, true)`.
    fn negate_bool_in_place(&mut self, i: u32, x: V, changed: &mut bool) -> Option<V> {
        if let Some((1, k)) = self.int_k(x) {
            return Some(self.bool(k == 0));
        }
        if let Some(orig) = self.is_bool_not(x) {
            return Some(orig);
        }
        if let V::Inst(j) = x
            && let Op::Cmp(p, a, b) = self.insts[j as usize].op
            && (p <= pred::TRUE || (pred::EQ..=pred::SLE).contains(&p))
        {
            let opp = opposite(p);
            if opp == pred::FALSE {
                return Some(self.bool(false));
            }
            if opp == pred::TRUE {
                return Some(self.bool(true));
            }
            // Never emit `fcmp one` (`pred::ONE`): the AMD D3D12 driver
            // treats it as `une`.
            if opp != pred::ONE {
                self.insts[i as usize].op = Op::Cmp(opp, a, b);
                *changed = true;
                return None;
            }
        }
        let yes = self.bool(true);
        let already = matches!(
            self.insts[i as usize].op,
            Op::Bin(Bin::Xor, a, b) if (a == x && b == yes) || (a == yes && b == x)
        );
        if !already {
            self.insts[i as usize].op = Op::Bin(Bin::Xor, x, yes);
            *changed = true;
        }
        None
    }

    /// If `v` is an integer instruction of form `(x op c)` (with either operand
    /// order for commutative `op`), returns `Some((x, c))`.
    fn bin_with_const(&self, v: V, want: Bin) -> Option<(V, u64)> {
        let V::Inst(j) = v else { return None };
        let Op::Bin(op, a, b) = self.insts[j as usize].op else {
            return None;
        };
        if op != want {
            return None;
        }
        match (self.int_k(a), self.int_k(b)) {
            (None, Some((_, k))) => Some((a, k)),
            (Some((_, k)), None)
                if matches!(op, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor) =>
            {
                Some((b, k))
            }
            _ => None,
        }
    }

    /// If `v` is a two-valued integer driven by an `i1` condition `c`, returns
    /// `(c, value_when_true, value_when_false)` masked to `bits`.
    fn two_valued_int(&self, v: V, bits: u32) -> Option<(V, u64, u64)> {
        if bits == 1 && self.int_k(v).is_none() {
            return Some((v, 1, 0));
        }
        let V::Inst(j) = v else { return None };
        match self.insts[j as usize].op {
            Op::Select(c, t, f) => {
                let (_, k1) = self.int_k(t)?;
                let (_, k2) = self.int_k(f)?;
                Some((c, k1, k2))
            }
            Op::Cast(Cast::ZExt, b) if self.int_bits(self.type_of(b)) == Some(1) => {
                Some((b, 1, 0))
            }
            Op::Cast(Cast::SExt, b) if self.int_bits(self.type_of(b)) == Some(1) => {
                Some((b, mask(bits), 0))
            }
            _ => None,
        }
    }

    fn is_complement(&self, a: V, b: V, bits: u32, all: u64) -> bool {
        if self
            .bin_with_const(a, Bin::Xor)
            .is_some_and(|(x, c)| x == b && c == all)
            || self
                .bin_with_const(b, Bin::Xor)
                .is_some_and(|(x, c)| x == a && c == all)
        {
            return true;
        }
        if bits == 1
            && let (V::Inst(ia), V::Inst(ib)) = (a, b)
            && let (&Op::Cmp(pa, xa, ya), &Op::Cmp(pb, xb, yb)) =
                (&self.insts[ia as usize].op, &self.insts[ib as usize].op)
            && (pa <= pred::TRUE || (pred::EQ..=pred::SLE).contains(&pa))
            && (pb <= pred::TRUE || (pred::EQ..=pred::SLE).contains(&pb))
            && xa == xb
            && ya == yb
            && opposite(pa) == pb
        {
            return true;
        }
        false
    }

    /// The value instruction `i` is known to have without it, if any: a
    /// constant or an earlier value. May instead give `i` simpler operands
    /// (`changed` says so).
    fn simplify(&mut self, i: u32, changed: &mut bool) -> Option<V> {
        let ty = self.insts[i as usize].ty;
        match self.insts[i as usize].op {
            Op::Bin(op, a, b) => {
                // Floats: `x + 0.0`, `x * 1.0` and the like are not `x` for
                // every `x` (a negative zero, a signalling NaN).
                let bits = self.int_bits(ty)?;
                let (ka, kb) = (self.int_k(a).map(|k| k.1), self.int_k(b).map(|k| k.1));
                let all = mask(bits);
                if let (Some(x), Some(y)) = (ka, kb) {
                    // A shift by the width or more and a division by zero
                    // (or signed MIN / -1) have no defined result: left as they are.
                    let amount = u32::try_from(y).ok().filter(|&y| y < bits);
                    let r = match op {
                        Bin::Add => x.wrapping_add(y),
                        Bin::Sub => x.wrapping_sub(y),
                        Bin::Mul => x.wrapping_mul(y),
                        Bin::And => x & y,
                        Bin::Or => x | y,
                        Bin::Xor => x ^ y,
                        Bin::Shl => x << amount?,
                        Bin::LShr => x >> amount?,
                        Bin::AShr => (signed(bits, x) >> amount?) as u64,
                        Bin::UDiv if y != 0 => x / y,
                        Bin::SDiv
                            if y != 0
                                && !(signed(bits, y) == -1 && x == (1u64 << (bits - 1))) =>
                        {
                            (signed(bits, x) / signed(bits, y)) as u64
                        }
                        Bin::URem if y != 0 => x % y,
                        _ => return None,
                    };
                    return Some(self.k(ty, bits, r));
                }
                // Direct single-instruction identities.
                match (op, ka, kb) {
                    (
                        Bin::Add | Bin::Sub | Bin::Or | Bin::Xor | Bin::Shl | Bin::LShr | Bin::AShr,
                        _,
                        Some(0),
                    ) => return Some(a),
                    (Bin::Add | Bin::Or | Bin::Xor, Some(0), _) => return Some(b),
                    (Bin::Mul | Bin::UDiv, _, Some(1)) => return Some(a),
                    (Bin::SDiv, _, Some(1)) if bits > 1 => return Some(a),
                    (Bin::Mul, Some(1), _) => return Some(b),
                    (Bin::Mul | Bin::And, _, Some(0)) => return Some(b),
                    (Bin::Mul | Bin::And, Some(0), _) => return Some(a),
                    (Bin::URem, _, Some(1)) => return Some(self.k(ty, bits, 0)),
                    (Bin::And, _, Some(m)) if m == all => return Some(a),
                    (Bin::And, Some(m), _) if m == all => return Some(b),
                    (Bin::Or, _, Some(m)) if m == all => return Some(b),
                    (Bin::Or, Some(m), _) if m == all => return Some(a),
                    (Bin::And | Bin::Or, _, _) if a == b => return Some(a),
                    (Bin::Sub | Bin::Xor, _, _) if a == b => return Some(self.k(ty, bits, 0)),
                    _ => {}
                }
                // Algebraic, bitwise, shift-mask, and power-of-two strength reduction.
                match op {
                    Bin::Xor => {
                        if bits == 1 {
                            match (ka, kb) {
                                (None, Some(1)) => return self.negate_bool_in_place(i, a, changed),
                                (Some(1), None) => return self.negate_bool_in_place(i, b, changed),
                                _ => {}
                            }
                        }
                        let const_pair = match (ka, kb) {
                            (None, Some(c2)) => Some((a, c2)),
                            (Some(c2), None) => Some((b, c2)),
                            _ => None,
                        };
                        if let Some((other, c2)) = const_pair
                            && let Some((x, c1)) = self.bin_with_const(other, Bin::Xor)
                        {
                            let c = (c1 ^ c2) & all;
                            if c == 0 {
                                return Some(x);
                            }
                            let ck = self.k(ty, bits, c);
                            self.insts[i as usize].op = Op::Bin(Bin::Xor, x, ck);
                            *changed = true;
                            return None;
                        }
                        // `(x ^ y) ^ y => x` and symmetric forms.
                        if let V::Inst(j) = a
                            && let Op::Bin(Bin::Xor, x, y) = self.insts[j as usize].op
                        {
                            if y == b {
                                return Some(x);
                            }
                            if x == b {
                                return Some(y);
                            }
                        }
                        if let V::Inst(j) = b
                            && let Op::Bin(Bin::Xor, x, y) = self.insts[j as usize].op
                        {
                            if y == a {
                                return Some(x);
                            }
                            if x == a {
                                return Some(y);
                            }
                        }
                        None
                    }
                    Bin::Add => {
                        let const_pair = match (ka, kb) {
                            (None, Some(c2)) => Some((a, c2)),
                            (Some(c2), None) => Some((b, c2)),
                            _ => None,
                        };
                        if let Some((other, c2)) = const_pair {
                            if let Some((x, c1)) = self.bin_with_const(other, Bin::Add) {
                                let c = c1.wrapping_add(c2) & all;
                                if c == 0 {
                                    return Some(x);
                                }
                                let ck = self.k(ty, bits, c);
                                self.insts[i as usize].op = Op::Bin(Bin::Add, x, ck);
                                *changed = true;
                                return None;
                            }
                            if let Some((x, c1)) = self.bin_with_const(other, Bin::Sub) {
                                let d = c2.wrapping_sub(c1) & all;
                                if d == 0 {
                                    return Some(x);
                                }
                                let dk = self.k(ty, bits, d);
                                self.insts[i as usize].op = Op::Bin(Bin::Add, x, dk);
                                *changed = true;
                                return None;
                            }
                        }
                        // `(x - y) + y => x` and `y + (x - y) => x`.
                        if let V::Inst(j) = a
                            && let Op::Bin(Bin::Sub, x, y) = self.insts[j as usize].op
                            && y == b
                        {
                            return Some(x);
                        }
                        if let V::Inst(j) = b
                            && let Op::Bin(Bin::Sub, x, y) = self.insts[j as usize].op
                            && y == a
                        {
                            return Some(x);
                        }
                        None
                    }
                    Bin::Sub => {
                        if let Some(c2) = kb {
                            if let Some((x, c1)) = self.bin_with_const(a, Bin::Sub) {
                                let c = c1.wrapping_add(c2) & all;
                                if c == 0 {
                                    return Some(x);
                                }
                                let ck = self.k(ty, bits, c);
                                self.insts[i as usize].op = Op::Bin(Bin::Sub, x, ck);
                                *changed = true;
                                return None;
                            }
                            if let Some((x, c1)) = self.bin_with_const(a, Bin::Add) {
                                let d = c1.wrapping_sub(c2) & all;
                                if d == 0 {
                                    return Some(x);
                                }
                                let dk = self.k(ty, bits, d);
                                self.insts[i as usize].op = Op::Bin(Bin::Add, x, dk);
                                *changed = true;
                                return None;
                            }
                        }
                        // `(x + y) - y => x` and `(y + x) - y => x`.
                        if let V::Inst(j) = a
                            && let Op::Bin(Bin::Add, x, y) = self.insts[j as usize].op
                        {
                            if y == b {
                                return Some(x);
                            }
                            if x == b {
                                return Some(y);
                            }
                        }
                        None
                    }
                    Bin::And => {
                        if self.is_complement(a, b, bits, all) {
                            return Some(self.k(ty, bits, 0));
                        }
                        if let V::Inst(j) = a
                            && let Op::Bin(Bin::Or, x, y) = self.insts[j as usize].op
                            && (x == b || y == b)
                        {
                            return Some(b);
                        }
                        if let V::Inst(j) = b
                            && let Op::Bin(Bin::Or, x, y) = self.insts[j as usize].op
                            && (x == a || y == a)
                        {
                            return Some(a);
                        }
                        let const_pair = match (ka, kb) {
                            (None, Some(c2)) => Some((a, c2)),
                            (Some(c2), None) => Some((b, c2)),
                            _ => None,
                        };
                        if let Some((other, c2)) = const_pair {
                            if let Some((x, c1)) = self.bin_with_const(other, Bin::And) {
                                let c = c1 & c2;
                                if c == 0 {
                                    return Some(self.k(ty, bits, 0));
                                }
                                if c == c1 {
                                    return Some(other);
                                }
                                let ck = self.k(ty, bits, c);
                                self.insts[i as usize].op = Op::Bin(Bin::And, x, ck);
                                *changed = true;
                                return None;
                            }
                            if let Some((_, s)) = self.bin_with_const(other, Bin::Shl)
                                && s > 0
                                && s < u64::from(bits)
                            {
                                let valid = (all << s) & all;
                                if c2 & valid == 0 {
                                    return Some(self.k(ty, bits, 0));
                                }
                                if c2 & valid == valid {
                                    return Some(other);
                                }
                            }
                            if let Some((_, s)) = self.bin_with_const(other, Bin::LShr)
                                && s > 0
                                && s < u64::from(bits)
                            {
                                let valid = all >> s;
                                if c2 & valid == 0 {
                                    return Some(self.k(ty, bits, 0));
                                }
                                if c2 & valid == valid {
                                    return Some(other);
                                }
                            }
                            if let Some((x, c1)) = self.bin_with_const(other, Bin::Or) {
                                if c1 & c2 == c2 {
                                    return Some(self.k(ty, bits, c2));
                                }
                                if c1 & c2 == 0 {
                                    let ck = self.k(ty, bits, c2);
                                    self.insts[i as usize].op = Op::Bin(Bin::And, x, ck);
                                    *changed = true;
                                    return None;
                                }
                            }
                            // `and(zext i1 b, c)` is `zext i1 b` when bit 0 is set, else 0.
                            if let V::Inst(z) = other
                                && let Op::Cast(Cast::ZExt, src) = self.insts[z as usize].op
                                && self.int_bits(self.type_of(src)) == Some(1)
                            {
                                return Some(if c2 & 1 != 0 {
                                    other
                                } else {
                                    self.k(ty, bits, 0)
                                });
                            }
                        }
                        None
                    }
                    Bin::Or => {
                        if self.is_complement(a, b, bits, all) {
                            return Some(self.k(ty, bits, all));
                        }
                        if let V::Inst(j) = a
                            && let Op::Bin(Bin::And, x, y) = self.insts[j as usize].op
                            && (x == b || y == b)
                        {
                            return Some(b);
                        }
                        if let V::Inst(j) = b
                            && let Op::Bin(Bin::And, x, y) = self.insts[j as usize].op
                            && (x == a || y == a)
                        {
                            return Some(a);
                        }
                        let const_pair = match (ka, kb) {
                            (None, Some(c2)) => Some((a, c2)),
                            (Some(c2), None) => Some((b, c2)),
                            _ => None,
                        };
                        if let Some((other, c2)) = const_pair {
                            if let Some((x, c1)) = self.bin_with_const(other, Bin::Or) {
                                let c = (c1 | c2) & all;
                                if c == all {
                                    return Some(self.k(ty, bits, all));
                                }
                                if c == c1 {
                                    return Some(other);
                                }
                                let ck = self.k(ty, bits, c);
                                self.insts[i as usize].op = Op::Bin(Bin::Or, x, ck);
                                *changed = true;
                                return None;
                            }
                            if let Some((x, c1)) = self.bin_with_const(other, Bin::And)
                                && (c1 | c2) & all == all
                            {
                                let ck = self.k(ty, bits, c2);
                                self.insts[i as usize].op = Op::Bin(Bin::Or, x, ck);
                                *changed = true;
                                return None;
                            }
                        }
                        None
                    }
                    Bin::Shl | Bin::LShr | Bin::AShr => {
                        if let Some(c2) = kb
                            && c2 < u64::from(bits)
                        {
                            if let Some((x, c1)) = self.bin_with_const(a, op)
                                && c1 < u64::from(bits)
                                && let Some(sum) = c1.checked_add(c2)
                            {
                                if sum < u64::from(bits) {
                                    let sk = self.k(ty, bits, sum);
                                    self.insts[i as usize].op = Op::Bin(op, x, sk);
                                    *changed = true;
                                    return None;
                                }
                                if matches!(op, Bin::Shl | Bin::LShr) {
                                    return Some(self.k(ty, bits, 0));
                                }
                                let max_s = u64::from(bits - 1);
                                if c1 == max_s {
                                    return Some(a);
                                }
                                let sk = self.k(ty, bits, max_s);
                                self.insts[i as usize].op = Op::Bin(Bin::AShr, x, sk);
                                *changed = true;
                                return None;
                            }
                            if c2 > 0
                                && matches!(op, Bin::Shl | Bin::LShr)
                                && let Some((x, m)) = self.bin_with_const(a, Bin::And)
                            {
                                let (kept, valid) = if op == Bin::Shl {
                                    ((m << c2) & all, (all << c2) & all)
                                } else {
                                    (m >> c2, all >> c2)
                                };
                                if kept == 0 {
                                    return Some(self.k(ty, bits, 0));
                                }
                                if kept == valid {
                                    self.insts[i as usize].op = Op::Bin(op, x, b);
                                    *changed = true;
                                    return None;
                                }
                            }
                        }
                        None
                    }
                    Bin::Mul => {
                        let const_pair = match (ka, kb) {
                            (None, Some(c)) => Some((a, c)),
                            (Some(c), None) => Some((b, c)),
                            _ => None,
                        };
                        if let Some((other, c2)) = const_pair {
                            let folded = if let Some((x, c1)) = self.bin_with_const(other, Bin::Mul)
                            {
                                Some((x, c1.wrapping_mul(c2) & all))
                            } else if let Some((x, s)) = self.bin_with_const(other, Bin::Shl)
                                && s > 0
                                && s < u64::from(bits)
                            {
                                Some((x, (c2 << s) & all))
                            } else {
                                None
                            };
                            if let Some((x, c)) = folded {
                                if c == 0 {
                                    return Some(self.k(ty, bits, 0));
                                }
                                if c == 1 {
                                    return Some(x);
                                }
                                if c.is_power_of_two() {
                                    let sh = self.k(ty, bits, u64::from(c.trailing_zeros()));
                                    self.insts[i as usize].op = Op::Bin(Bin::Shl, x, sh);
                                } else {
                                    let ck = self.k(ty, bits, c);
                                    self.insts[i as usize].op = Op::Bin(Bin::Mul, x, ck);
                                }
                                *changed = true;
                                return None;
                            }
                            if c2 > 1 && c2.is_power_of_two() {
                                let sh = self.k(ty, bits, u64::from(c2.trailing_zeros()));
                                self.insts[i as usize].op = Op::Bin(Bin::Shl, other, sh);
                                *changed = true;
                            }
                        }
                        None
                    }
                    Bin::UDiv => {
                        if let Some(c) = kb
                            && c > 1
                            && c.is_power_of_two()
                        {
                            let sh = self.k(ty, bits, u64::from(c.trailing_zeros()));
                            self.insts[i as usize].op = Op::Bin(Bin::LShr, a, sh);
                            *changed = true;
                        }
                        None
                    }
                    Bin::URem => {
                        if let Some(c) = kb
                            && c > 1
                            && c.is_power_of_two()
                        {
                            let m = self.k(ty, bits, c - 1);
                            self.insts[i as usize].op = Op::Bin(Bin::And, a, m);
                            *changed = true;
                        }
                        None
                    }
                    _ => None,
                }
            }
            Op::Cmp(p, a, b) if p <= pred::TRUE => {
                if p == pred::FALSE {
                    return Some(self.bool(false));
                }
                if p == pred::TRUE {
                    return Some(self.bool(true));
                }
                // Two float constants compare one way (`v_mul_legacy` asks
                // whether its constant factor is zero).
                let (V::Const(x), V::Const(y)) = (a, b) else {
                    return None;
                };
                let (Const::Float(x), Const::Float(y)) =
                    (&self.consts[x as usize].1, &self.consts[y as usize].1)
                else {
                    return None;
                };
                let (x, y) = (f32::from_bits(*x), f32::from_bits(*y));
                let unordered = x.is_nan() || y.is_nan();
                // Bits 0-2 of a predicate: equal, greater, less; bit 3:
                // or unordered.
                let holds = if unordered {
                    p & 8 != 0
                } else {
                    (p & 1 != 0 && x == y) || (p & 2 != 0 && x > y) || (p & 4 != 0 && x < y)
                };
                Some(self.bool(holds))
            }
            Op::Cmp(p, a, b) => {
                if !(pred::EQ..=pred::SLE).contains(&p) {
                    return None;
                }
                let holds = |x: u64, y: u64, bits: u32| {
                    let (sx, sy) = (signed(bits, x), signed(bits, y));
                    match p {
                        pred::EQ => x == y,
                        pred::NE => x != y,
                        pred::IUGT => x > y,
                        pred::IUGE => x >= y,
                        pred::IULT => x < y,
                        pred::IULE => x <= y,
                        pred::SGT => sx > sy,
                        pred::SGE => sx >= sy,
                        pred::SLT => sx < sy,
                        _ => sx <= sy,
                    }
                };
                if let (Some((bits, x)), Some((_, y))) = (self.int_k(a), self.int_k(b)) {
                    return Some(self.bool(holds(x, y, bits)));
                }
                if a == b {
                    return Some(self.bool(holds(0, 0, 32)));
                }
                // Comparing `select(c, k1, k2)`, `zext i1 c`, `sext i1 c`, or
                // `i1` against an integer constant reduces directly to a
                // constant, `c`, or `!c`.
                let reduced = if let Some((bits, k)) = self.int_k(b)
                    && let Some((c, k1, k2)) = self.two_valued_int(a, bits)
                {
                    Some((c, holds(k1, k, bits), holds(k2, k, bits)))
                } else if let Some((bits, k)) = self.int_k(a)
                    && let Some((c, k1, k2)) = self.two_valued_int(b, bits)
                {
                    Some((c, holds(k, k1, bits), holds(k, k2, bits)))
                } else {
                    None
                };
                if let Some((c, wt, wf)) = reduced {
                    return match (wt, wf) {
                        (true, true) => Some(self.bool(true)),
                        (false, false) => Some(self.bool(false)),
                        (true, false) => Some(c),
                        (false, true) => self.negate_bool_in_place(i, c, changed),
                    };
                }
                None
            }
            Op::Select(mut c, mut t, mut f) => {
                let mut inner = false;
                while let Some(not_c) = self.is_bool_not(c) {
                    c = not_c;
                    std::mem::swap(&mut t, &mut f);
                    inner = true;
                }
                if let Some((_, c)) = self.int_k(c) {
                    return Some(if c != 0 { t } else { f });
                }
                // Under the same condition an inner select is one of its
                // operands (two guarded writes of one register in a row).
                while let V::Inst(x) = t
                    && let Op::Select(c2, t2, _) = self.insts[x as usize].op
                    && c2 == c
                {
                    (t, inner) = (t2, true);
                }
                while let V::Inst(x) = f
                    && let Op::Select(c2, _, f2) = self.insts[x as usize].op
                    && c2 == c
                {
                    (f, inner) = (f2, true);
                }
                if t == f {
                    return Some(t);
                }
                if self.int_bits(ty) == Some(1) {
                    let (kt, kf) = (self.int_k(t).map(|k| k.1), self.int_k(f).map(|k| k.1));
                    match (kt, kf) {
                        (Some(1), Some(0)) => return Some(c),
                        (Some(0), Some(1)) => return self.negate_bool_in_place(i, c, changed),
                        (Some(1), _) => {
                            if f == c {
                                return Some(c);
                            }
                            self.insts[i as usize].op = Op::Bin(Bin::Or, c, f);
                            *changed = true;
                            return None;
                        }
                        (_, Some(0)) => {
                            if t == c {
                                return Some(c);
                            }
                            self.insts[i as usize].op = Op::Bin(Bin::And, c, t);
                            *changed = true;
                            return None;
                        }
                        _ => {}
                    }
                    if t == c {
                        self.insts[i as usize].op = Op::Bin(Bin::Or, c, f);
                        *changed = true;
                        return None;
                    }
                    if f == c {
                        self.insts[i as usize].op = Op::Bin(Bin::And, c, t);
                        *changed = true;
                        return None;
                    }
                }
                if inner {
                    self.insts[i as usize].op = Op::Select(c, t, f);
                    *changed = true;
                }
                None
            }
            Op::Cast(op, x) => {
                let from = self.type_of(x);
                let through = match x {
                    V::Inst(y) => match self.insts[y as usize].op {
                        Op::Cast(op2, z) => Some((op2, z)),
                        _ => None,
                    },
                    _ => None,
                };
                match op {
                    Cast::Bitcast => {
                        if from == ty {
                            return Some(x);
                        }
                        // There and back: the bits are the same.
                        if let Some((Cast::Bitcast, z)) = through
                            && self.type_of(z) == ty
                        {
                            return Some(z);
                        }
                        if let V::Inst(s) = x
                            && let Op::Select(c, a, b) = self.insts[s as usize].op
                            && let Some(a2) = self.free_bitcast(a, from, ty)
                            && let Some(b2) = self.free_bitcast(b, from, ty)
                        {
                            self.insts[i as usize].op = Op::Select(c, a2, b2);
                            *changed = true;
                            return None;
                        }
                        self.const_bitcast(x, from, ty)
                    }
                    Cast::ZExt | Cast::SExt | Cast::Trunc => {
                        let to = self.int_bits(ty)?;
                        if let Some((bits, k)) = self.int_k(x) {
                            let k = if op == Cast::SExt {
                                signed(bits, k) as u64
                            } else {
                                k
                            };
                            return Some(self.k(ty, to, k));
                        }
                        // Widened and narrowed again.
                        if op == Cast::Trunc
                            && let Some((Cast::ZExt | Cast::SExt, z)) = through
                            && self.type_of(z) == ty
                        {
                            return Some(z);
                        }
                        None
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Constant bitcast `from -> to` without emitting an instruction.
    fn const_bitcast(&mut self, v: V, from: Ty, to: Ty) -> Option<V> {
        let V::Const(c) = v else { return None };
        let to_float = matches!(self.types[to.0 as usize], TypeDef::Float);
        match self.consts[c as usize].1 {
            Const::Int(bits) if to_float && self.int_bits(from) == Some(32) => {
                Some(self.f32(bits as u32))
            }
            Const::Float(bits) if self.int_bits(to) == Some(32) => {
                Some(self.int_const(to, i64::from(bits as i32)))
            }
            Const::Undef => Some(self.undef(to)),
            _ => None,
        }
    }

    /// Reinterprets `v` (`from -> to`) for free when `v` is an inverse bitcast
    /// from `to` or a bitcastable constant.
    fn free_bitcast(&mut self, v: V, from: Ty, to: Ty) -> Option<V> {
        if let V::Inst(j) = v
            && let Op::Cast(Cast::Bitcast, z) = self.insts[j as usize].op
            && self.type_of(z) == to
        {
            return Some(z);
        }
        self.const_bitcast(v, from, to)
    }

    /// Whether `ty` is an indivisible scalar leaf (never a struct/array aggregate).
    fn is_scalar_ty(&self, ty: Ty) -> bool {
        matches!(
            self.types[ty.0 as usize],
            TypeDef::Int(_) | TypeDef::Float | TypeDef::Double | TypeDef::Ptr(..)
        )
    }

    /// Traces pointer `v` through arbitrarily deep GEP chains to its root
    /// global and canonical, provably in-bounds, non-overlapping scalar-leaf
    /// path (or [`PtrPath::Dynamic`] for any dynamic, out-of-bounds, negative,
    /// aggregate, or non-canonical pointer).
    fn trace_ptr(&self, mut v: V, escaped: &[bool]) -> (PtrRoot, PtrPath) {
        let mut hops: Vec<(Ty, Ty, Vec<V>)> = Vec::new();
        for _ in 0..=self.insts.len() {
            match v {
                V::Global(g) => {
                    let global = &self.globals[g as usize];
                    let root = if global.init.is_some() {
                        PtrRoot::ConstGlobal(g)
                    } else if escaped.get(g as usize).copied().unwrap_or(true) {
                        PtrRoot::Unknown
                    } else if global.space == 0 {
                        PtrRoot::PrivateGlobal(g)
                    } else if global.space == 3 {
                        PtrRoot::SharedGlobal(g)
                    } else {
                        PtrRoot::Unknown
                    };
                    let mut cur_ty = global.ty;
                    let g_space = global.space;
                    let mut path: Vec<u64> = Vec::new();
                    let mut parent_array_len: Option<u32> = None;
                    for (gep_ty, res_ty, idx) in hops.into_iter().rev() {
                        if gep_ty != cur_ty || idx.is_empty() {
                            return (root, PtrPath::Dynamic);
                        }
                        let mut consts = Vec::with_capacity(idx.len());
                        for ix in idx {
                            let Some((bits, k)) = self.int_k(ix) else {
                                return (root, PtrPath::Dynamic);
                            };
                            if bits == 0 {
                                return (root, PtrPath::Dynamic);
                            }
                            consts.push(signed(bits, k));
                        }
                        let s0 = consts[0];
                        if s0 != 0 {
                            let (Some(len), Some(last)) = (parent_array_len, path.last_mut())
                            else {
                                return (root, PtrPath::Dynamic);
                            };
                            let next = i128::from(*last) + i128::from(s0);
                            if next < 0 || next >= i128::from(len) {
                                return (root, PtrPath::Dynamic);
                            }
                            *last = next as u64;
                        }
                        for &s in &consts[1..] {
                            if s < 0 {
                                return (root, PtrPath::Dynamic);
                            }
                            match &self.types[cur_ty.0 as usize] {
                                TypeDef::Array(len, elem) if (s as u64) < u64::from(*len) => {
                                    path.push(s as u64);
                                    parent_array_len = Some(*len);
                                    cur_ty = *elem;
                                }
                                TypeDef::Struct(_, fields) if (s as u64) < fields.len() as u64 => {
                                    path.push(s as u64);
                                    parent_array_len = None;
                                    cur_ty = fields[s as usize];
                                }
                                _ => return (root, PtrPath::Dynamic),
                            }
                        }
                        if !matches!(
                            self.types[res_ty.0 as usize],
                            TypeDef::Ptr(pt, sp) if pt == cur_ty && sp == g_space
                        ) {
                            return (root, PtrPath::Dynamic);
                        }
                    }
                    if !self.is_scalar_ty(cur_ty) {
                        return (root, PtrPath::Dynamic);
                    }
                    return (root, PtrPath::Const(cur_ty, path));
                }
                V::Inst(id) => {
                    let inst = &self.insts[id as usize];
                    let Op::Gep(gep_ty, base, idx) = &inst.op else {
                        return (PtrRoot::Unknown, PtrPath::Dynamic);
                    };
                    hops.push((*gep_ty, inst.ty, idx.clone()));
                    v = *base;
                }
                _ => return (PtrRoot::Unknown, PtrPath::Dynamic),
            }
        }
        (PtrRoot::Unknown, PtrPath::Dynamic)
    }

    /// Per global: whether its address (or any GEP derived from it) escapes
    /// beyond direct `Gep`/`Load`/`Store`/`AtomicRmw`/`CmpXchg` pointer slots.
    fn escaped_globals(&self, order: &[usize]) -> Vec<bool> {
        let mut escaped = vec![false; self.globals.len()];
        if escaped.is_empty() {
            return escaped;
        }
        let mut gep_root: Vec<Option<u32>> = vec![None; self.insts.len()];
        let root_of = |gep_root: &[Option<u32>], v: V| match v {
            V::Global(g) => Some(g),
            V::Inst(i) => gep_root[i as usize],
            _ => None,
        };
        // Collect GEP roots in RPO order (bases dominate derived GEPs).
        for &b in order {
            for &i in &self.blocks[b].body {
                if let Op::Gep(_, base, _) = self.insts[i as usize].op {
                    gep_root[i as usize] = root_of(&gep_root, base);
                }
            }
        }
        let mark = |escaped: &mut [bool], gep_root: &[Option<u32>], v: V| {
            if let Some(g) = root_of(gep_root, v) {
                escaped[g as usize] = true;
            }
        };
        for &b in order {
            for &i in self.blocks[b].phis.iter().chain(&self.blocks[b].body) {
                match &self.insts[i as usize].op {
                    Op::Gep(_, _, idx) => {
                        for &ix in idx {
                            mark(&mut escaped, &gep_root, ix);
                        }
                    }
                    Op::Load(_) => {}
                    Op::Store(_, val) | Op::AtomicRmw(_, _, val) => {
                        mark(&mut escaped, &gep_root, *val);
                    }
                    Op::CmpXchg(_, exp, new) => {
                        mark(&mut escaped, &gep_root, *exp);
                        mark(&mut escaped, &gep_root, *new);
                    }
                    other => {
                        for_each_operand(other, |v| mark(&mut escaped, &gep_root, v));
                    }
                }
            }
        }
        escaped
    }

    /// Whether `p` is a provably in-bounds constant pointer to a scalar of
    /// type `val_ty` inside an immutable constant global (safe to load
    /// speculatively during LICM).
    fn is_in_bounds_const_global_ptr(&self, p: V, val_ty: Ty) -> bool {
        matches!(
            self.trace_ptr(p, &[]),
            (PtrRoot::ConstGlobal(_), PtrPath::Const(leaf_ty, _)) if leaf_ty == val_ty
        )
    }

    fn op_of(&self, v: V) -> Option<&Op> {
        let V::Inst(i) = v else { return None };
        Some(&self.insts[i as usize].op)
    }

    fn undef_value(&self, v: V) -> bool {
        matches!(v, V::Const(c) if matches!(self.consts[c as usize].1, Const::Undef))
    }

    fn call_args_of(&self, v: V, name: &str) -> Option<&[V]> {
        let V::Inst(i) = v else { return None };
        let Op::Call(f, args) = &self.insts[i as usize].op else {
            return None;
        };
        (self.funcs[*f as usize].name == name).then_some(&args[..])
    }

    fn binary_i32_operands(&self, op: &Op, opcode: i64) -> Option<(V, V)> {
        let Op::Call(f, args) = op else { return None };
        let [code, a, b] = args[..] else {
            return None;
        };
        (self.int_value(code) == Some(opcode) && self.funcs[*f as usize].name == "dx.op.binary.i32")
            .then_some((a, b))
    }

    /// The unsigned input and limit of a DXIL UMin with at least one constant operand.
    fn umin_limit(&self, op: &Op) -> Option<(V, u64)> {
        let (a, b) = self.binary_i32_operands(op, 40)?;
        self.int_k(b)
            .map(|(_, limit)| (a, limit))
            .or_else(|| self.int_k(a).map(|(_, limit)| (b, limit)))
    }

    fn and_mask(&self, v: V, k: u32) -> Option<V> {
        let &Op::Bin(Bin::And, a, b) = self.op_of(v)? else {
            return None;
        };
        [(a, b), (b, a)]
            .into_iter()
            .find_map(|(a, b)| (self.int_k(b) == Some((32, k.into()))).then_some(a))
    }

    fn unary_arg(&self, v: V, name: &str, opcode: i64) -> Option<V> {
        let &[code, x] = self.call_args_of(v, name)? else {
            return None;
        };
        (self.int_value(code) == Some(opcode)).then_some(x)
    }

    fn fold_bitcast(&mut self, v: V, to: Ty) -> Option<V> {
        let from = self.type_of(v);
        if from == to {
            return Some(v);
        }
        if let Some(&Op::Cast(Cast::Bitcast, x)) = self.op_of(v)
            && self.type_of(x) == to
        {
            return Some(x);
        }
        self.const_bitcast(v, from, to)
    }

    /// For a raw-buffer SRV `dx.op.rawBufferLoad.*` (`ResourceProperties` kind
    /// `11`), returns `(func, args, source_handle)` from `annotateHandle`.
    fn raw_srv_load(&self, i: u32) -> Option<(u32, &[V], V)> {
        let Op::Call(f, args) = &self.insts[i as usize].op else {
            return None;
        };
        if !self.funcs[*f as usize]
            .name
            .starts_with("dx.op.rawBufferLoad.")
        {
            return None;
        }
        let V::Inst(handle) = *args.get(1)? else {
            return None;
        };
        let Op::Call(annotate, a) = &self.insts[handle as usize].op else {
            return None;
        };
        if self.funcs[*annotate as usize].name != "dx.op.annotateHandle" {
            return None;
        }
        let V::Const(props) = *a.get(2)? else {
            return None;
        };
        let Const::Aggregate(words) = &self.consts[props as usize].1 else {
            return None;
        };
        // RawBuffer SRV, no UAV/coherent/ROV flags.
        let src = *a.get(1)?;
        (self.int_k(V::Const(*words.first()?)) == Some((32, 11)))
            .then_some((*f, args.as_slice(), src))
    }

    fn raw_read_args(&self, v: V) -> Option<(u32, &[V], u32)> {
        let Op::Call(f, args) = self.op_of(v)? else {
            return None;
        };
        if !matches!(
            self.funcs[*f as usize].name.as_str(),
            "dx.op.rawBufferLoad.i32" | "dx.op.rawBufferLoad.f32"
        ) {
            return None;
        }
        let [_, _, at, element, mask, align] = args[..] else {
            return None;
        };
        // Raw, byte-addressed loads. Structured accesses have different
        // bounds, including the stride of the individual record.
        if !self.undef_value(element)
            || self.undef_value(at)
            || !self
                .int_k(align)
                .is_some_and(|(bits, k)| bits == 32 && k >= 4)
        {
            return None;
        }
        let width = match self.int_k(mask) {
            Some((8, 1)) => 1,
            Some((8, 3)) => 2,
            Some((8, 7)) => 3,
            Some((8, 15)) => 4,
            _ => return None,
        };
        Some((*f, args, width))
    }

    /// A conservative bound for integer address expressions. Stop at unknown
    /// producers and at arithmetic that could wrap at the operand's width.
    ///
    /// Ported from VODKA v0.6.3 (`INT_RANGE`, GPL-3.0-or-later).
    fn unsigned_max(&self, v: V, bits: u32, depth: u32) -> u64 {
        if let Some((_, k)) = self.int_k(v) {
            return k;
        }
        let full = mask(bits);
        let V::Inst(i) = v else { return full };
        if depth == 0 {
            return full;
        }
        let bound = |x| self.unsigned_max(x, bits, depth - 1);
        let constant = |x| self.int_k(x).map(|(_, k)| k);
        let op = &self.insts[i as usize].op;
        match *op {
            Op::Bin(Bin::And, a, b) => {
                let a = bound(a);
                if a == 0 { 0 } else { a.min(bound(b)) }
            }
            Op::Bin(Bin::Or | Bin::Xor, a, b) => {
                // The numeric maximum is not itself a mask of possible bits.
                let possible = |x| {
                    constant(x).unwrap_or_else(|| {
                        u64::MAX.checked_shr(bound(x).leading_zeros()).unwrap_or(0)
                    })
                };
                let a = possible(a);
                if a == full { full } else { a | possible(b) }
            }
            Op::Bin(Bin::Add, a, b) => bound(a).saturating_add(bound(b)).min(full),
            Op::Bin(Bin::Mul, a, b) => bound(a).saturating_mul(bound(b)).min(full),
            Op::Bin(Bin::LShr | Bin::Shl, a, b) => {
                let Some(n) = constant(b).filter(|&n| n < u64::from(bits)) else {
                    return full;
                };
                let max = bound(a);
                if matches!(op, Op::Bin(Bin::LShr, ..)) {
                    max >> n
                } else if max <= full >> n {
                    max << n
                } else {
                    full & (full << n)
                }
            }
            Op::Cast(Cast::ZExt, x) => {
                let Some(from) = self.int_bits(self.type_of(x)) else {
                    return full;
                };
                self.unsigned_max(x, from, depth - 1)
            }
            Op::Select(_, a, b) => {
                let a_max = bound(a);
                if a_max == full {
                    full
                } else {
                    a_max.max(bound(b))
                }
            }
            Op::Phi(ref incoming) if !incoming.is_empty() => {
                // A cycle reaches the depth limit and contributes the full
                // range, unless a mask or clamp on the back edge bounds it.
                let mut max = 0;
                for &(x, _) in incoming {
                    max = max.max(bound(x));
                    if max == full {
                        break;
                    }
                }
                max
            }
            Op::Call(f, ref args) => {
                let name = self.funcs[f as usize].name.as_str();
                if name == "dx.op.legacyF32ToF16"
                    && args.first().and_then(|&op| self.int_value(op)) == Some(130)
                {
                    0xFFFF
                } else if name == "dx.op.unaryBits.i32"
                    && args.len() == 2
                    && self.int_value(args[0]) == Some(31)
                {
                    32
                } else if name == "dx.op.waveGetLaneIndex" {
                    let mw = crate::emit::lower::host_max_wave();
                    if mw > 0 && mw <= 64 {
                        u64::from(mw - 1).min(full)
                    } else {
                        full
                    }
                } else if name == "dx.op.tertiary.i32"
                    && args.len() == 4
                    && self.int_value(args[0]) == Some(52)
                    && let Some((_, w)) = self.int_k(args[1])
                {
                    let w = (w as u32) & 31;
                    (1u64 << w) - 1
                } else if name == "dx.op.tertiary.i32"
                    && let &[opcode, a, b, c] = args.as_slice()
                    && self.int_value(opcode) == Some(49)
                {
                    bound(a)
                        .saturating_mul(bound(b))
                        .saturating_add(bound(c))
                        .min(full)
                } else if let Some((a, b)) = self.binary_i32_operands(op, 40) {
                    bound(a).min(bound(b))
                } else if let Some((a, b)) = self.binary_i32_operands(op, 39) {
                    bound(a).max(bound(b))
                } else {
                    full
                }
            }
            _ => full,
        }
    }

    fn add_cannot_wrap(&self, a: V, b: V, bits: u32, depth: u32) -> bool {
        self.unsigned_max(a, bits, depth)
            .checked_add(self.unsigned_max(b, bits, depth))
            .is_some_and(|max| max <= mask(bits))
    }

    fn low_bits_zero(&self, v: V, count: u32, depth: u32) -> bool {
        if count == 0 {
            return true;
        }
        if let Some((_, k)) = self.int_k(v) {
            return k.trailing_zeros() >= count;
        }
        if depth == 0 {
            return false;
        }
        let aligned = |x| self.low_bits_zero(x, count, depth - 1);
        match self.op_of(v) {
            Some(&Op::Bin(Bin::Shl, x, s)) => self.int_k(s).is_some_and(|(bits, s)| {
                s < u64::from(bits)
                    && self.low_bits_zero(x, count.saturating_sub(s as u32), depth - 1)
            }),
            Some(&Op::Bin(Bin::Add | Bin::Sub | Bin::Or | Bin::Xor, a, b))
            | Some(&Op::Select(_, a, b)) => aligned(a) && aligned(b),
            Some(&Op::Bin(Bin::And, a, b)) => aligned(a) || aligned(b),
            _ => false,
        }
    }

    /// The sum in UMax(sum, term) is already at least term if it cannot wrap.
    fn nonwrapping_max_sum(&self, op: &Op) -> Option<V> {
        let (a, b) = self.binary_i32_operands(op, 39)?;
        for (sum, term) in [(a, b), (b, a)] {
            if let Some(&Op::Bin(Bin::Add, x, y)) = self.op_of(sum)
                && (term == x || term == y)
                && self.add_cannot_wrap(x, y, 32, 8)
            {
                return Some(sum);
            }
        }
        None
    }

    /// [`INT_RANGE`]: folds integer address operations and composes casts
    /// without changing width or signedness.
    fn simplify_integer(&mut self, i: u32, changed: &mut bool) -> Option<V> {
        let inst = &self.insts[i as usize];
        match inst.op {
            Op::Cmp(pred::IULT, sum, base) => {
                let &Op::Bin(Bin::Add, a, b) = self.op_of(sum)? else {
                    return None;
                };
                let bits = self.int_bits(self.type_of(sum))?;
                if (base == a || base == b) && self.add_cannot_wrap(a, b, bits, 8) {
                    return Some(self.bool(false));
                }
                None
            }
            Op::Call(..) => {
                if let Some(sum) = self.nonwrapping_max_sum(&inst.op) {
                    return Some(sum);
                }
                let (x, limit) = self.umin_limit(&inst.op)?;
                if self.unsigned_max(x, 32, 6) <= limit {
                    return Some(x);
                }
                if self.int_k(x).is_some() {
                    return Some(self.k(inst.ty, 32, limit));
                }
                // If the outer clamp is tighter, apply it directly to the input.
                if let V::Inst(inner) = x
                    && let Some((input, inner_limit)) =
                        self.umin_limit(&self.insts[inner as usize].op)
                    && limit <= inner_limit
                    && let Op::Call(_, args) = &mut self.insts[i as usize].op
                {
                    for arg in &mut args[1..] {
                        if *arg == x {
                            *arg = input;
                        }
                    }
                    *changed = true;
                }
                None
            }
            Op::Bin(Bin::And, a, b) => {
                let (x, bits, k) = self
                    .int_k(b)
                    .map(|(w, k)| (a, w, k))
                    .or_else(|| self.int_k(a).map(|(w, k)| (b, w, k)))?;
                let max = self.unsigned_max(x, bits, 6);
                let possible = u64::MAX.checked_shr(max.leading_zeros()).unwrap_or(0);
                let cleared = possible & !k;
                let count = u64::BITS - cleared.leading_zeros();
                self.low_bits_zero(x, count, 4).then_some(x)
            }
            Op::Cast(outer @ (Cast::Trunc | Cast::ZExt | Cast::SExt), V::Inst(inner)) => {
                let Op::Cast(extension @ (Cast::ZExt | Cast::SExt), x) =
                    self.insts[inner as usize].op
                else {
                    return None;
                };
                let cast = match outer {
                    Cast::Trunc => {
                        let to = self.int_bits(inst.ty)?;
                        let from = self.int_bits(self.type_of(x))?;
                        match to.cmp(&from) {
                            std::cmp::Ordering::Less => Cast::Trunc,
                            std::cmp::Ordering::Equal => return Some(x),
                            std::cmp::Ordering::Greater => extension,
                        }
                    }
                    Cast::SExt => extension,
                    Cast::ZExt if extension == Cast::ZExt => Cast::ZExt,
                    _ => return None,
                };
                self.insts[i as usize].op = Op::Cast(cast, x);
                *changed = true;
                None
            }
            _ => None,
        }
    }

    fn match_mbcnt_clamped_32(&self, v: V) -> Option<V> {
        let V::Inst(idx) = v else {
            return None;
        };
        match &self.insts[idx as usize].op {
            Op::Select(cond, t, f) => {
                let V::Inst(ci) = *cond else { return None };
                let Op::Cmp(p, x, k) = self.insts[ci as usize].op else {
                    return None;
                };
                if self.int_k(k) != Some((32, 32)) {
                    return None;
                }
                match p {
                    pred::IUGE if self.int_k(*t) == Some((32, 32)) && *f == x => Some(x),
                    pred::IULT if self.int_k(*f) == Some((32, 32)) && *t == x => Some(x),
                    _ => None,
                }
            }
            Op::Call(f, args) if self.funcs[*f as usize].name == "dx.op.binary.i32" => {
                let [op_v, a, b] = args.as_slice() else {
                    return None;
                };
                if self.int_k(*op_v) != Some((32, 40)) {
                    return None;
                }
                if self.int_k(*b) == Some((32, 32)) {
                    Some(*a)
                } else if self.int_k(*a) == Some((32, 32)) {
                    Some(*b)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn low_ones_width(&self, v: V) -> Option<V> {
        let &Op::Bin(Bin::Sub, shifted, one) = self.op_of(v)? else {
            return None;
        };
        let &Op::Bin(Bin::Shl, base, n) = self.op_of(shifted)? else {
            return None;
        };
        (self.int_k(one) == Some((32, 1)) && base == one).then_some(n)
    }

    /// The comparison of an unsigned value against 32, with the true side
    /// taken at 32 and above.
    fn at_least_32(&self, test: V) -> Option<V> {
        match *self.op_of(test)? {
            Op::Cmp(pred::IUGE, x, n) | Op::Cmp(pred::IULE, n, x)
                if self.int_k(n) == Some((32, 32)) =>
            {
                Some(x)
            }
            Op::Cmp(pred::IUGT, x, n) | Op::Cmp(pred::IULT, n, x)
                if self.int_k(n) == Some((32, 31)) =>
            {
                Some(x)
            }
            _ => None,
        }
    }

    fn countbits_clamp(&self, bits: V) -> Option<V> {
        let &Op::Select(test, full, partial) = self.op_of(bits)? else {
            return None;
        };
        let x = self.at_least_32(test)?;
        let n = self.low_ones_width(partial)?;
        if self.int_k(full) != Some((32, u32::MAX.into())) {
            return None;
        }
        if self.and_mask(n, 31) == Some(x) || (n == x && self.unsigned_max(x, 32, 6) <= 31) {
            return Some(x);
        }
        // Reuse may have narrowed (x & 63) & 31 to x & 31.
        let base = self.and_mask(x, 63)?;
        (self.and_mask(n, 31) == Some(base)).then_some(x)
    }

    fn lane_count_pair(&self, a: V, b: V) -> Option<V> {
        for (low, high) in [(a, b), (b, a)] {
            let candidate = |low, high| {
                let y = self.match_mbcnt_clamped_32(high)?;
                let &Op::Select(test, zero, sub) = self.op_of(y)? else {
                    return None;
                };
                let &Op::Bin(Bin::Sub, x, n) = self.op_of(sub)? else {
                    return None;
                };
                let clamped = self.match_mbcnt_clamped_32(low) == Some(x);
                if !clamped && !(low == x && self.unsigned_max(x, 32, 6) <= 32) {
                    return None;
                }
                let low_half = match *self.op_of(test)? {
                    Op::Cmp(pred::IULT, v, k) | Op::Cmp(pred::IUGT, k, v) => {
                        v == x && self.int_k(k) == Some((32, 32))
                    }
                    Op::Cmp(pred::IULE, v, k) | Op::Cmp(pred::IUGE, k, v) => {
                        v == x && self.int_k(k) == Some((32, 31))
                    }
                    _ => false,
                };
                (low_half && self.int_k(n) == Some((32, 32)) && self.int_k(zero) == Some((32, 0)))
                    .then_some(x)
            };
            if let Some(x) = candidate(low, high) {
                return Some(x);
            }
        }
        None
    }

    fn replace_with_umin(&mut self, i: u32, x: V, limit: u32, changed: &mut bool) -> Option<V> {
        if self.unsigned_max(x, 32, 8) <= u64::from(limit) {
            return Some(x);
        }
        let ty = self.int(32);
        let ty = self.func_ty(ty, vec![ty; 3]);
        let V::Func(f) = self.function("dx.op.binary.i32", ty, Some(Attr::ReadNone), false) else {
            unreachable!()
        };
        let code = self.i32(40);
        let k = self.i32(limit);
        self.insts[i as usize].op = Op::Call(f, vec![code, x, k]);
        *changed = true;
        None
    }

    /// Recognise the two-instruction forms of a narrow bitfield extract (`ubfe`/`ibfe`).
    /// Keep the operation in the same block and preserve its i32 result.
    ///
    /// Ported from VODKA v0.6.3 (`IDIOMS`, GPL-3.0-or-later).
    fn bitfield_extract(&mut self, i: u32) -> Option<(u32, u32, V, V)> {
        if self.int_bits(self.insts[i as usize].ty) != Some(32) {
            return None;
        }
        let shift = |v| match self.int_k(v) {
            Some((32, n @ 0..=31)) => Some(n as u32),
            _ => None,
        };
        match self.insts[i as usize].op {
            Op::Bin(Bin::And, a, b) => {
                let (x, bits) = self
                    .int_k(b)
                    .map(|bits| (a, bits))
                    .or_else(|| self.int_k(a).map(|bits| (b, bits)))?;
                let (32, bits) = bits else { return None };
                let width = bits.trailing_ones();
                if !(1..=31).contains(&width) || mask(width) != bits {
                    return None;
                }
                let &Op::Bin(Bin::LShr, value, offset) = self.op_of(x)? else {
                    return None;
                };
                // Unlike a plain shift, Ubfe takes its offset modulo 32.
                (self.unsigned_max(offset, 32, 6) <= 31).then_some((52, width, offset, value))
            }
            Op::Bin(right @ (Bin::LShr | Bin::AShr), x, r) => {
                let &Op::Bin(Bin::Shl, value, l) = self.op_of(x)? else {
                    return None;
                };
                let (l, r) = (shift(l)?, shift(r)?);
                if l == 0 || r < l {
                    return None;
                }
                let opcode = if right == Bin::AShr { 51 } else { 52 };
                Some((opcode, 32 - r, self.i32(r - l), value))
            }
            _ => None,
        }
    }

    /// [`IDIOMS`]: folds bitfield extracts (`ubfe`/`ibfe`), `countbits` lane-mask
    /// clamps, and 64-lane `mbcnt` sums.
    fn fold_idiom(&mut self, i: u32, changed: &mut bool) -> Option<V> {
        if let Some((opcode, width, offset, value)) = self.bitfield_extract(i) {
            let ty = self.int(32);
            let sig = self.func_ty(ty, vec![ty; 4]);
            let V::Func(f) = self.function("dx.op.tertiary.i32", sig, Some(Attr::ReadNone), false)
            else {
                unreachable!()
            };
            let code = self.i32(opcode);
            let width = self.i32(width);
            self.insts[i as usize].op = Op::Call(f, vec![code, width, offset, value]);
            *changed = true;
            return None;
        }
        if let Op::Bin(Bin::Add, a, b) = self.insts[i as usize].op
            && let Some(x) = self.lane_count_pair(a, b)
        {
            return self.replace_with_umin(i, x, 64, changed);
        }
        let v = V::Inst(i);
        if let Some(bits) = self.unary_arg(v, "dx.op.unaryBits.i32", 31) {
            if let Some((32, bits)) = self.int_k(bits) {
                return Some(self.i32(bits.count_ones()));
            }
            if let Some(x) = self.countbits_clamp(bits) {
                return self.replace_with_umin(i, x, 32, changed);
            }
            let n = self.low_ones_width(bits)?;
            return (self.unsigned_max(n, 32, 6) <= 31).then_some(n);
        }
        None
    }

    fn quad_float_read(&self, v: V, reads: &HashSet<V>) -> Option<(V, u64)> {
        let &Op::Cast(Cast::Bitcast, read) = self.op_of(v)? else {
            return None;
        };
        if !reads.contains(&read) {
            return None;
        }
        let &[code, x, lane] = self.call_args_of(read, "dx.op.quadReadLaneAt.i32")? else {
            return None;
        };
        let (32, lane) = self.int_k(lane)? else {
            return None;
        };
        (self.int_value(code) == Some(122)).then_some((x, lane))
    }

    fn quad_difference(&self, i: u32, reads: &HashSet<V>) -> Option<(V, u32, u32)> {
        let inst = &self.insts[i as usize];
        let Op::Bin(Bin::Sub, a, b) = inst.op else {
            return None;
        };
        if self.types[inst.ty.0 as usize] != TypeDef::Float {
            return None;
        }
        let (x, a) = self.quad_float_read(a, reads)?;
        let (y, b) = self.quad_float_read(b, reads)?;
        if x != y {
            return None;
        }
        let opcode = match (a, b) {
            (1, 0) | (3, 2) => 85,
            (2, 0) | (3, 1) => 86,
            _ => return None,
        };
        Some((x, opcode, b as u32))
    }

    /// [`IDIOMS`]: folds exact quad-lane float differences in whole-quad pixel
    /// blocks into DXIL fine derivatives (`derivFineX`/`derivFineY`) + lane read.
    fn fold_quad_derivatives(&mut self) -> bool {
        let reached = self.reached();
        let mut changed = false;
        for block in 0..self.blocks.len() {
            if !reached[block] || !self.whole_quad.contains(&block) {
                continue;
            }
            let mut reads = HashSet::new();
            let mut floats = HashMap::new();
            for i in std::mem::take(&mut self.blocks[block].body) {
                if let Some((x, opcode, lane)) = self.quad_difference(i, &reads) {
                    let (float, i32t) = (self.float(), self.int(32));
                    let input = *floats.entry(x).or_insert_with(|| {
                        if let Some(&Op::Cast(Cast::Bitcast, f)) = self.op_of(x)
                            && self.type_of(f) == float
                        {
                            f
                        } else {
                            self.cast(block, Cast::Bitcast, x, float)
                        }
                    });
                    // DXIL coarse derivatives may choose either row or column.
                    // Compute the fine difference, then take it from the named pair.
                    let ty = self.func_ty(float, vec![i32t, float]);
                    let f = self.function("dx.op.unary.f32", ty, Some(Attr::ReadNone), false);
                    let code = self.i32(opcode);
                    let fine = self.call(block, f, vec![code, input]);
                    let ty = self.func_ty(float, vec![i32t, float, i32t]);
                    let V::Func(f) =
                        self.function("dx.op.quadReadLaneAt.f32", ty, Some(Attr::NoUnwind), false)
                    else {
                        unreachable!()
                    };
                    let code = self.i32(122);
                    let lane = self.i32(lane);
                    self.insts[i as usize].op = Op::Call(f, vec![code, fine, lane]);
                    changed = true;
                } else if let Op::Call(f, _) = self.insts[i as usize].op {
                    match self.funcs[f as usize].name.as_str() {
                        "dx.op.quadReadLaneAt.i32" => {
                            reads.insert(V::Inst(i));
                        }
                        "dx.op.discard" => reads.clear(),
                        _ => {}
                    }
                }
                self.blocks[block].body.push(i);
            }
        }
        changed
    }

    /// [`IDIOMS`]: VGPRs carry float bits through chains of selects and phis,
    /// including back edges. Retype a connected set of joins together when all
    /// of its inputs are float bits and its only external uses cast back to float.
    fn retype_float_joins(&mut self) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let reached = self.reached();
        let (float, i32t) = (self.float(), self.int(32));
        let instructions = || {
            self.blocks
                .iter()
                .enumerate()
                .filter(|&(b, _)| reached[b])
                .flat_map(|(_, blk)| blk.phis.iter().chain(&blk.body).copied())
        };
        let joins: Vec<_> = instructions()
            .filter(|&i| {
                let inst = &self.insts[i as usize];
                inst.ty == i32t && matches!(inst.op, Op::Phi(_) | Op::Select(..))
            })
            .collect();
        if joins.is_empty() {
            return false;
        }
        let mut index = vec![None; self.insts.len()];
        for (n, &i) in joins.iter().enumerate() {
            index[i as usize] = Some(n);
        }
        let join_index = |v: V| match v {
            V::Inst(i) => index[i as usize],
            _ => None,
        };
        let mut neighbors = vec![Vec::new(); joins.len()];
        let mut blocked = vec![false; joins.len()];
        for (n, &i) in joins.iter().enumerate() {
            let mut input = |v| {
                if let Some(m) = join_index(v) {
                    if n != m {
                        neighbors[n].push(m);
                        neighbors[m].push(n);
                    }
                } else if !matches!(
                    v,
                    V::Const(c)
                        if matches!(self.consts[c as usize].1, Const::Int(_) | Const::Undef)
                ) && !matches!(
                    self.op_of(v),
                    Some(&Op::Cast(Cast::Bitcast, f)) if self.type_of(f) == float
                ) {
                    blocked[n] = true;
                }
            };
            match &self.insts[i as usize].op {
                Op::Phi(incoming) => incoming.iter().for_each(|&(v, _)| input(v)),
                &Op::Select(_, a, b) => {
                    input(a);
                    input(b);
                }
                _ => unreachable!(),
            }
        }
        let mut casts = Vec::new();
        let mut block_use = |v| {
            if let Some(n) = join_index(v) {
                blocked[n] = true;
            }
        };
        for i in instructions() {
            let inst = &self.insts[i as usize];
            if let Op::Cast(Cast::Bitcast, v) = inst.op
                && inst.ty == float
                && let Some(n) = join_index(v)
            {
                casts.push((i, n));
            } else if index[i as usize].is_none() {
                for_each_operand(&inst.op, &mut block_use);
            }
        }
        for md in &self.mds {
            if let MdDef::Value(_, v) = *md {
                block_use(v);
            }
        }
        let mut seen = vec![false; joins.len()];
        let mut convert = vec![false; joins.len()];
        let mut repl = vec![None; self.insts.len()];
        let mut changed = false;
        for (cast, n) in casts {
            if !seen[n] {
                let mut component = vec![n];
                seen[n] = true;
                let mut cursor = 0;
                while let Some(&m) = component.get(cursor) {
                    cursor += 1;
                    for &next in &neighbors[m] {
                        if !seen[next] {
                            seen[next] = true;
                            component.push(next);
                        }
                    }
                }
                if component.iter().all(|&m| !blocked[m]) {
                    for m in component {
                        convert[m] = true;
                    }
                }
            }
            if convert[n] {
                repl[cast as usize] = Some(V::Inst(joins[n]));
                changed = true;
            }
        }
        if !changed {
            return false;
        }
        for (n, &i) in joins.iter().enumerate() {
            if !convert[n] {
                continue;
            }
            let mut op = self.insts[i as usize].op.clone();
            let mut input = |v: V| {
                if join_index(v).is_some() {
                    v
                } else if self.undef_value(v) {
                    self.undef(float)
                } else {
                    self.fold_bitcast(v, float).expect("proved float bits")
                }
            };
            match &mut op {
                Op::Phi(incoming) => incoming.iter_mut().for_each(|(v, _)| *v = input(*v)),
                Op::Select(_, a, b) => {
                    *a = input(*a);
                    *b = input(*b);
                }
                _ => unreachable!(),
            }
            self.insts[i as usize] = Inst { ty: float, op };
        }
        self.rewrite_values(&repl);
        true
    }

    /// Splits a raw-buffer byte address into provably non-wrapping additive
    /// terms and a constant byte offset, peeling provably redundant clamps,
    /// overflow checks, and disjoint ORs.
    fn split_byte_address(&self, at: V, depth: u32, terms: &mut Vec<V>, offset: &mut u32) {
        if let Some((32, k)) = self.int_k(at) {
            *offset = offset.wrapping_add(k as u32);
            return;
        }
        if depth != 0
            && let Some(op) = self.op_of(at)
        {
            let next = depth - 1;
            if let Some((x, limit)) = self.umin_limit(op)
                && self.unsigned_max(x, 32, 8) <= limit
            {
                return self.split_byte_address(x, next, terms, offset);
            }
            if let Some(sum) = self.nonwrapping_max_sum(op) {
                return self.split_byte_address(sum, next, terms, offset);
            }
            if let Op::Select(c, _, sum) = *op
                && let Some(&Op::Cmp(pred::IULT, checked_sum, base)) = self.op_of(c)
                && sum == checked_sum
                && let Some(&Op::Bin(Bin::Add, a, b)) = self.op_of(sum)
                && (base == a || base == b)
                && self.add_cannot_wrap(a, b, 32, 8)
            {
                return self.split_byte_address(sum, next, terms, offset);
            }
            if let Op::Bin(Bin::Add, a, b) = *op
                && self.add_cannot_wrap(a, b, 32, 8)
            {
                self.split_byte_address(a, next, terms, offset);
                return self.split_byte_address(b, next, terms, offset);
            }
            if let Op::Bin(Bin::Or, a, b) = *op {
                for (base, literal) in [(a, b), (b, a)] {
                    if let Some((32, k)) = self.int_k(literal)
                        && self.low_bits_zero(base, u64::BITS - k.leading_zeros(), 6)
                    {
                        *offset = offset.wrapping_add(k as u32);
                        return self.split_byte_address(base, next, terms, offset);
                    }
                }
            }
        }
        terms.push(at);
    }

    /// Per instruction: how the handles `createHandleFromHeap` makes with it as
    /// their index take it (`1` = uniform, `2` = non-uniform, `0` = none).
    ///
    /// Keeps a `getDimensions` non-uniform handle's index separate from a uniform
    /// load handle's index in [`Self::merge`] and [`Self::hoist_heap_handles`] so
    /// AMD's `amdxc64` does not crash (`+0x861b9f`, read `0x8`, LarpCity `#1723`).
    fn heap_index_kinds(&self) -> Vec<u8> {
        const UNIFORM_INDEX: u8 = 1;
        const NON_UNIFORM_INDEX: u8 = 2;
        let mut kinds = vec![0u8; self.insts.len()];
        for blk in &self.blocks {
            for &id in &blk.body {
                let Some(inst) = self.insts.get(id as usize) else {
                    continue;
                };
                let Op::Call(f, args) = &inst.op else {
                    continue;
                };
                let Some(func) = self.funcs.get(*f as usize) else {
                    continue;
                };
                if !func.name.starts_with("dx.op.createHandleFromHeap") {
                    continue;
                }
                let (Some(&V::Inst(index)), Some(&flag)) = (args.get(1), args.get(3)) else {
                    continue;
                };
                if let Some(slot) = kinds.get_mut(index as usize) {
                    *slot |= match self.int_k(flag) {
                        Some((_, 0)) => UNIFORM_INDEX,
                        _ => NON_UNIFORM_INDEX,
                    };
                }
            }
        }
        kinds
    }

    fn rewrite_values(&mut self, repl: &[Option<V>]) {
        // Everything that read a replaced value reads its replacement
        // (joins read values from blocks walked after them).
        for blk in &mut self.blocks {
            blk.phis.retain(|&p| repl[p as usize].is_none());
            if let Some(Term::CondBr(c, t, f)) = blk.term {
                blk.term = Some(Term::CondBr(resolve(repl, c), t, f));
            }
        }
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for blk in blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                map_operands(&mut insts[i as usize].op, |v| resolve(repl, v));
            }
        }
    }

    /// What kind of instruction `i` is for merging.
    fn class(&self, effects: &[Effect], i: u32) -> Effect {
        match &self.insts[i as usize].op {
            Op::Bin(..)
            | Op::Cast(..)
            | Op::Cmp(..)
            | Op::Select(..)
            | Op::Extract(..)
            | Op::Gep(..) => Effect::Pure,
            Op::VolatileLoad(_) => Effect::Reads,
            Op::Load(p) => {
                // A constant table reads the same whatever is stored (walk
                // arbitrarily deep GEP chains).
                let mut cur = *p;
                for _ in 0..=self.insts.len() {
                    match cur {
                        V::Global(g) if self.globals[g as usize].init.is_some() => {
                            return Effect::Pure;
                        }
                        V::Inst(g) => match &self.insts[g as usize].op {
                            Op::Gep(_, base, _) => cur = *base,
                            _ => break,
                        },
                        _ => break,
                    }
                }
                Effect::Reads
            }
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => Effect::Writes,
            Op::Phi(_) => Effect::Lanes,
            Op::Call(f, args) => {
                let eff = effects
                    .get(*f as usize)
                    .copied()
                    .unwrap_or_else(|| effect(&self.funcs[*f as usize]));
                if eff == Effect::Pure
                    && self.funcs[*f as usize].name == "dx.op.unary.f32"
                    && args
                        .first()
                        .and_then(|&c| self.int_k(c))
                        .is_some_and(|(_, op)| (83..=86).contains(&op))
                {
                    Effect::Lanes
                } else {
                    eff
                }
            }
        }
    }

    fn key(&self, i: u32) -> Option<Key> {
        let inst = &self.insts[i as usize];
        Some(match &inst.op {
            Op::Bin(op, a, b) => {
                // Integer sums, products and bit operations whichever way
                // round; float ones as written (which NaN an operation of
                // two NaNs gives is the hardware's choice by operand).
                let commutes = matches!(op, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                    && self.int_bits(inst.ty).is_some();
                let (a, b) = if commutes && b < a {
                    (*b, *a)
                } else {
                    (*a, *b)
                };
                Key::Bin(*op as u8, a, b)
            }
            Op::Cast(op, v) => Key::Cast(*op as u8, inst.ty, *v),
            Op::Cmp(p, a, b) => {
                let (cp, ca, cb) = canonical_cmp(*p, *a, *b);
                Key::Cmp(cp, ca, cb)
            }
            Op::Select(c, t, f) => Key::Select(*c, *t, *f),
            Op::Extract(a, n) => Key::Extract(*a, *n),
            // A size query stays where the lowering put it on an AMD host: AMD's D3D12
            // compiler (RDNA4) crashes making the pipeline of some compute programs when
            // one `getDimensions` serves the uses of another below it.
            Op::Call(f, _)
                if crate::emit::lower::host_is_amd()
                    && self.funcs[*f as usize].name == "dx.op.getDimensions" =>
            {
                return None;
            }
            Op::Call(f, args) => {
                let mut norm = args.clone();
                let ctx = KeyCtx {
                    insts: &self.insts,
                    types: &self.types,
                    funcs: &self.funcs,
                    consts: &self.consts,
                    amd: crate::emit::lower::host_is_amd(),
                };
                if ctx.call_commutes(*f, &norm) && norm[2] < norm[1] {
                    norm.swap(1, 2);
                }
                Key::Call(*f, norm)
            }
            Op::Gep(ty, p, idx) => Key::Gep(*ty, *p, idx.clone()),
            Op::Load(p) => Key::Load(*p),
            _ => return None,
        })
    }

    /// [`FOLD`], [`REUSE`], [`FACTS`], [`LOADS`], [`BARRIERS`], [`INT_RANGE`],
    /// and [`IDIOMS`]: one walk over the dominator tree. Returns whether
    /// anything changed.
    fn merge(&mut self, passes: u32) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let amd = crate::emit::lower::host_is_amd();
        let mut index_kinds = self.heap_index_kinds();
        let kinds_apart = |kinds: &[u8], i: u32, first: V| {
            let V::Inst(f) = first else { return false };
            let (a, b) = (kinds[i as usize], kinds[f as usize]);
            a != 0 && b != 0 && a != b
        };
        let effects = self.effects();
        let tree = self.dominator_tree();
        let escaped = self.escaped_globals(&tree.order);
        let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
        let mut changed = false;
        // Joins of one value: until none is left (one gone can leave
        // another with one value).
        if passes & FOLD != 0 {
            let mut again = true;
            while again {
                again = false;
                for &b in &tree.order {
                    for &p in &self.blocks[b].phis {
                        if repl[p as usize].is_some() {
                            continue;
                        }
                        let Op::Phi(incoming) = &self.insts[p as usize].op else {
                            continue;
                        };
                        let mut one = None;
                        let mut same = true;
                        for &(v, _) in incoming {
                            let v = resolve(&repl, v);
                            if v == V::Inst(p) {
                                continue;
                            }
                            match one {
                                None => one = Some(v),
                                Some(o) if o == v => {}
                                Some(_) => same = false,
                            }
                        }
                        if let (true, Some(v)) = (same, one) {
                            repl[p as usize] = Some(v);
                            again = true;
                            changed = true;
                        }
                    }
                }
            }
        }
        // The values every path to the block being walked has computed
        // (those of the blocks above it in the tree, and its own so far).
        let mut known = InstSet::default();
        let mut known_undo: Vec<(u64, u32)> = Vec::new();
        // Per-block resource memory reads (`dx.op.*` with `Effect::Reads`).
        let mut read_mem = InstSet::default();
        // Per-block wave/quad lane ops (`Effect::Lanes`).
        let mut read_lanes = InstSet::default();
        // Per-block shared memory (LDS, space 3) tracked values.
        let mut shared_const: HashMap<(u32, Vec<u64>), V> = HashMap::new();
        let mut shared_dyn: HashMap<(u32, V, Ty), V> = HashMap::new();
        // Per-block escaped/unknown pointer loads.
        let mut unknown_loads: HashMap<V, V> = HashMap::new();
        // Per-block un-observed local/shared stores eligible for overwritten DSE.
        let mut pending_const_stores: HashMap<(u32, Vec<u64>), usize> = HashMap::new();
        let mut pending_dyn_stores: HashMap<(u32, V, Ty), usize> = HashMap::new();
        // Exit state of non-escaping thread-private globals for single-pred children.
        let mut exit_private: Vec<Option<PrivateVals>> = vec![None; self.blocks.len()];
        let mut facts = Facts::default();
        let mut joins: FxHashMap<Vec<(usize, V)>, V> = FxHashMap::default();
        let (yes, no) = (self.bool(true), self.bool(false));
        enum Step {
            Enter(usize),
            Leave(usize, usize, Learned),
        }
        let mut steps = vec![Step::Enter(0)];
        while let Some(step) = steps.pop() {
            let b = match step {
                Step::Enter(b) => b,
                Step::Leave(b, known_mark, learned) => {
                    for (hash, idx) in known_undo.drain(known_mark..) {
                        known.remove(hash, idx);
                    }
                    for v in learned.bits {
                        facts.bits.remove(&v);
                    }
                    for k in learned.compares {
                        facts.compares.remove(&k);
                    }
                    exit_private[b] = None;
                    continue;
                }
            };
            let known_mark = known_undo.len();
            // Reached from one block alone, by one side of its branch: the
            // condition is that side's, here and in every block below.
            let mut learned = Learned::default();
            if passes & FACTS != 0
                && let [p] = tree.preds[b][..]
                && let Some(Term::CondBr(c, t, f)) = self.blocks[p].term
                && t != f
            {
                self.learn(&repl, c, b == t, &mut facts, &mut learned, 8);
            }
            let known_bit = |facts: &Facts, v: V| match facts.bits.get(&v) {
                Some(true) => yes,
                Some(false) => no,
                None => v,
            };
            read_mem.clear();
            read_lanes.clear();
            shared_const.clear();
            shared_dyn.clear();
            unknown_loads.clear();
            pending_const_stores.clear();
            pending_dyn_stores.clear();
            let mut priv_vals = if passes & LOADS != 0
                && let [p] = tree.preds[b][..]
            {
                exit_private[p].clone().unwrap_or_default()
            } else {
                PrivateVals::default()
            };
            let mut barriers = BarrierState::default();
            let mut dropped_kept = false;
            // Two joins of the same values from the same blocks are one.
            if passes & REUSE != 0 && self.blocks[b].phis.len() > 1 {
                joins.clear();
                for &p in &self.blocks[b].phis {
                    if repl[p as usize].is_some() {
                        continue;
                    }
                    let ty = self.insts[p as usize].ty;
                    let Op::Phi(incoming) = &self.insts[p as usize].op else {
                        continue;
                    };
                    let mut key: Vec<(usize, V)> = Vec::with_capacity(incoming.len() + 1);
                    for &(v, from) in incoming {
                        key.push((from, resolve(&repl, v)));
                    }
                    key.sort_unstable();
                    // The type too: an undefined value of one type is not
                    // that of another.
                    key.push((ty.0 as usize, V::Global(u32::MAX)));
                    match joins.get(&key) {
                        Some(&first) if !kinds_apart(&index_kinds, p, first) => {
                            if let V::Inst(f) = first {
                                index_kinds[f as usize] |= index_kinds[p as usize];
                            }
                            repl[p as usize] = Some(first);
                            changed = true;
                        }
                        Some(_) => {}
                        None => {
                            joins.insert(key, V::Inst(p));
                        }
                    }
                }
            }
            let body = std::mem::take(&mut self.blocks[b].body);
            let mut kept = Vec::with_capacity(body.len());
            for i in body {
                map_operands(&mut self.insts[i as usize].op, |v| {
                    let v = resolve(&repl, v);
                    let bit = known_bit(&facts, v);
                    changed |= bit != v;
                    bit
                });
                if passes & FACTS != 0
                    && let Op::Cmp(p, x, y) = self.insts[i as usize].op
                    && let Some(&holds) = facts.compares.get(&canonical_cmp(p, x, y))
                {
                    repl[i as usize] = Some(if holds { yes } else { no });
                    changed = true;
                    continue;
                }
                if passes & FOLD != 0
                    && let Some(v) = self.simplify(i, &mut changed)
                {
                    repl[i as usize] = Some(v);
                    changed = true;
                    continue;
                }
                if passes & FOLD != 0 && passes & REUSE != 0 {
                    let mut folded_sel = false;
                    while let Op::Select(c1, t, f) = self.insts[i as usize].op {
                        let ctx = KeyCtx {
                            insts: &self.insts,
                            types: &self.types,
                            funcs: &self.funcs,
                            consts: &self.consts,
                            amd,
                        };
                        if let V::Inst(x) = t
                            && let Op::Select(c2, t2, f2) = self.insts[x as usize].op
                            && c1 != c2
                            && f2 == f
                            && let Some(both) = known.find_comm_int_bin(&ctx, Bin::And, c1, c2)
                        {
                            self.insts[i as usize].op = Op::Select(both, t2, f);
                            changed = true;
                            folded_sel = true;
                            continue;
                        }
                        if let V::Inst(x) = f
                            && let Op::Select(c2, t2, f2) = self.insts[x as usize].op
                            && c1 != c2
                            && t2 == t
                            && let Some(either) = known.find_comm_int_bin(&ctx, Bin::Or, c1, c2)
                        {
                            self.insts[i as usize].op = Op::Select(either, t, f2);
                            changed = true;
                            folded_sel = true;
                            continue;
                        }
                        break;
                    }
                    if folded_sel
                        && let Some(v) = self.simplify(i, &mut changed)
                    {
                        repl[i as usize] = Some(v);
                        changed = true;
                        continue;
                    }
                }
                if passes & FACTS != 0
                    && let Op::Cmp(p, x, y) = self.insts[i as usize].op
                    && let Some(&holds) = facts.compares.get(&canonical_cmp(p, x, y))
                {
                    repl[i as usize] = Some(if holds { yes } else { no });
                    changed = true;
                    continue;
                }
                if passes & INT_RANGE != 0
                    && let Some(v) = self.simplify_integer(i, &mut changed)
                {
                    repl[i as usize] = Some(v);
                    changed = true;
                    continue;
                }
                if passes & IDIOMS != 0
                    && let Some(v) = self.fold_idiom(i, &mut changed)
                {
                    repl[i as usize] = Some(v);
                    changed = true;
                    continue;
                }
                let class = self.class(&effects, i);
                if passes & REUSE != 0 && class == Effect::Pure {
                    let ctx = KeyCtx {
                        insts: &self.insts,
                        types: &self.types,
                        funcs: &self.funcs,
                        consts: &self.consts,
                        amd,
                    };
                    match known.get_or_insert(&ctx, i) {
                        Lookup::Hit(first) if !kinds_apart(&index_kinds, i, first) => {
                            if let V::Inst(f) = first {
                                index_kinds[f as usize] |= index_kinds[i as usize];
                            }
                            repl[i as usize] = Some(first);
                            changed = true;
                            continue;
                        }
                        Lookup::Hit(_) => {}
                        Lookup::Inserted(hash) => known_undo.push((hash, i)),
                        Lookup::Unkeyable => {}
                    }
                }
                match self.insts[i as usize].op.clone() {
                    Op::Load(_) if class == Effect::Pure => {
                        barriers.on_load(PtrRoot::ConstGlobal(0));
                    }
                    Op::Load(ptr) => {
                        if passes & (LOADS | BARRIERS) != 0 {
                            let val_ty = self.insts[i as usize].ty;
                            let (root, raw_path) = self.trace_ptr(ptr, &escaped);
                            if passes & LOADS != 0 {
                                let path = match raw_path {
                                    PtrPath::Const(leaf_ty, cp) if leaf_ty == val_ty => {
                                        PtrPath::Const(leaf_ty, cp)
                                    }
                                    _ => PtrPath::Dynamic,
                                };
                                match root {
                                    PtrRoot::PrivateGlobal(g) => {
                                        let hit = match &path {
                                            PtrPath::Const(_, cp) => {
                                                priv_vals.const_vals.get(&(g, cp.clone())).copied()
                                            }
                                            PtrPath::Dynamic => {
                                                priv_vals.dyn_vals.get(&(g, ptr, val_ty)).copied()
                                            }
                                        };
                                        if let Some(v) = hit
                                            && !kinds_apart(&index_kinds, i, v)
                                        {
                                            if let V::Inst(f) = v {
                                                index_kinds[f as usize] |= index_kinds[i as usize];
                                            }
                                            repl[i as usize] = Some(v);
                                            changed = true;
                                            continue;
                                        }
                                        match path {
                                            PtrPath::Const(_, cp) => {
                                                pending_const_stores
                                                    .retain(|(pg, pp), _| !(*pg == g && *pp == cp));
                                                pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                                priv_vals.const_vals.insert((g, cp), V::Inst(i));
                                            }
                                            PtrPath::Dynamic => {
                                                pending_const_stores.retain(|(pg, _), _| *pg != g);
                                                pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                                priv_vals
                                                    .dyn_vals
                                                    .insert((g, ptr, val_ty), V::Inst(i));
                                            }
                                        }
                                    }
                                    PtrRoot::SharedGlobal(g) => {
                                        let hit = match &path {
                                            PtrPath::Const(_, cp) => {
                                                shared_const.get(&(g, cp.clone())).copied()
                                            }
                                            PtrPath::Dynamic => {
                                                shared_dyn.get(&(g, ptr, val_ty)).copied()
                                            }
                                        };
                                        if let Some(v) = hit
                                            && !kinds_apart(&index_kinds, i, v)
                                        {
                                            if let V::Inst(f) = v {
                                                index_kinds[f as usize] |= index_kinds[i as usize];
                                            }
                                            repl[i as usize] = Some(v);
                                            changed = true;
                                            continue;
                                        }
                                        match path {
                                            PtrPath::Const(_, cp) => {
                                                pending_const_stores
                                                    .retain(|(pg, pp), _| !(*pg == g && *pp == cp));
                                                pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                                shared_const.insert((g, cp), V::Inst(i));
                                            }
                                            PtrPath::Dynamic => {
                                                pending_const_stores.retain(|(pg, _), _| *pg != g);
                                                pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                                shared_dyn.insert((g, ptr, val_ty), V::Inst(i));
                                            }
                                        }
                                    }
                                    PtrRoot::Unknown => {
                                        if let Some(&first) = unknown_loads.get(&ptr)
                                            && self.type_of(first) == val_ty
                                            && !kinds_apart(&index_kinds, i, first)
                                        {
                                            if let V::Inst(f) = first {
                                                index_kinds[f as usize] |= index_kinds[i as usize];
                                            }
                                            repl[i as usize] = Some(first);
                                            changed = true;
                                            continue;
                                        }
                                        unknown_loads.insert(ptr, V::Inst(i));
                                    }
                                    PtrRoot::ConstGlobal(_) => {}
                                }
                            }
                            barriers.on_load(root);
                        } else {
                            barriers.reset();
                        }
                    }
                    Op::Store(ptr, val) => {
                        if passes & LOADS != 0 {
                            let val_ty = self.type_of(val);
                            let (root, raw_path) = self.trace_ptr(ptr, &escaped);
                            let path = match raw_path {
                                PtrPath::Const(leaf_ty, cp) if leaf_ty == val_ty => {
                                    PtrPath::Const(leaf_ty, cp)
                                }
                                _ => PtrPath::Dynamic,
                            };
                            match root {
                                PtrRoot::PrivateGlobal(g) => match path {
                                    PtrPath::Const(_, cp) => {
                                        let slot = (g, cp);
                                        if priv_vals.const_vals.get(&slot) == Some(&val) {
                                            changed = true;
                                            continue;
                                        }
                                        if let Some(prev) = pending_const_stores.remove(&slot) {
                                            kept[prev] = u32::MAX;
                                            dropped_kept = true;
                                            changed = true;
                                        }
                                        priv_vals.dyn_vals.retain(|(pg, _, _), _| *pg != g);
                                        pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                        priv_vals.const_vals.insert(slot.clone(), val);
                                        let pos = kept.len();
                                        kept.push(i);
                                        pending_const_stores.insert(slot, pos);
                                        barriers.reset();
                                        continue;
                                    }
                                    PtrPath::Dynamic => {
                                        let slot = (g, ptr, val_ty);
                                        if priv_vals.dyn_vals.get(&slot) == Some(&val) {
                                            changed = true;
                                            continue;
                                        }
                                        if let Some(prev) = pending_dyn_stores.remove(&slot) {
                                            kept[prev] = u32::MAX;
                                            dropped_kept = true;
                                            changed = true;
                                        }
                                        pending_const_stores.retain(|(pg, _), _| *pg != g);
                                        pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                        priv_vals.const_vals.retain(|(pg, _), _| *pg != g);
                                        priv_vals.dyn_vals.retain(|(pg, _, _), _| *pg != g);
                                        priv_vals.dyn_vals.insert(slot, val);
                                        let pos = kept.len();
                                        kept.push(i);
                                        pending_dyn_stores.insert(slot, pos);
                                        barriers.reset();
                                        continue;
                                    }
                                },
                                PtrRoot::SharedGlobal(g) => match path {
                                    PtrPath::Const(_, cp) => {
                                        let slot = (g, cp);
                                        if let Some(prev) = pending_const_stores.remove(&slot) {
                                            kept[prev] = u32::MAX;
                                            dropped_kept = true;
                                            changed = true;
                                        }
                                        shared_dyn.retain(|(pg, _, _), _| *pg != g);
                                        pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                        // Do not forward space-3 store -> load: without a
                                        // barrier, another lane in the same wave can write the
                                        // same LDS slot (`lds[bucket] = lane; if (lds[bucket] == lane)`).
                                        shared_const.remove(&slot);
                                        let pos = kept.len();
                                        kept.push(i);
                                        pending_const_stores.insert(slot, pos);
                                        barriers.reset();
                                        continue;
                                    }
                                    PtrPath::Dynamic => {
                                        let slot = (g, ptr, val_ty);
                                        if let Some(prev) = pending_dyn_stores.remove(&slot) {
                                            kept[prev] = u32::MAX;
                                            dropped_kept = true;
                                            changed = true;
                                        }
                                        pending_const_stores.retain(|(pg, _), _| *pg != g);
                                        pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                        shared_const.retain(|(pg, _), _| *pg != g);
                                        shared_dyn.retain(|(pg, _, _), _| *pg != g);
                                        // Do not insert into `shared_dyn` on store (same
                                        // intra-wave LDS race as const-indexed stores).
                                        let pos = kept.len();
                                        kept.push(i);
                                        pending_dyn_stores.insert(slot, pos);
                                        barriers.reset();
                                        continue;
                                    }
                                },
                                PtrRoot::Unknown | PtrRoot::ConstGlobal(_) => {
                                    unknown_loads.clear();
                                }
                            }
                        }
                        barriers.reset();
                    }
                    Op::AtomicRmw(_, ptr, _) | Op::CmpXchg(ptr, _, _) => {
                        if passes & LOADS != 0 {
                            let (root, _) = self.trace_ptr(ptr, &escaped);
                            match root {
                                PtrRoot::PrivateGlobal(g) => {
                                    priv_vals.const_vals.retain(|(pg, _), _| *pg != g);
                                    priv_vals.dyn_vals.retain(|(pg, _, _), _| *pg != g);
                                    pending_const_stores.retain(|(pg, _), _| *pg != g);
                                    pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                }
                                PtrRoot::SharedGlobal(g) => {
                                    shared_const.retain(|(pg, _), _| *pg != g);
                                    shared_dyn.retain(|(pg, _, _), _| *pg != g);
                                    pending_const_stores.retain(|(pg, _), _| *pg != g);
                                    pending_dyn_stores.retain(|(pg, _, _), _| *pg != g);
                                }
                                PtrRoot::Unknown | PtrRoot::ConstGlobal(_) => {
                                    unknown_loads.clear();
                                }
                            }
                        }
                        barriers.reset();
                    }
                    Op::Call(f, args) => match class {
                        Effect::Reads => {
                            if passes & LOADS != 0 {
                                let ctx = KeyCtx {
                                    insts: &self.insts,
                                    types: &self.types,
                                    funcs: &self.funcs,
                                    consts: &self.consts,
                                    amd,
                                };
                                if let Lookup::Hit(first) = read_mem.get_or_insert(&ctx, i)
                                    && !kinds_apart(&index_kinds, i, first)
                                {
                                    if let V::Inst(f_id) = first {
                                        index_kinds[f_id as usize] |= index_kinds[i as usize];
                                    }
                                    repl[i as usize] = Some(first);
                                    changed = true;
                                    continue;
                                }
                            }
                            barriers.reset();
                        }
                        Effect::Lanes => {
                            if passes & LOADS != 0 {
                                let ctx = KeyCtx {
                                    insts: &self.insts,
                                    types: &self.types,
                                    funcs: &self.funcs,
                                    consts: &self.consts,
                                    amd,
                                };
                                if let Lookup::Hit(first) = read_lanes.get_or_insert(&ctx, i)
                                    && !kinds_apart(&index_kinds, i, first)
                                {
                                    if let V::Inst(f_id) = first {
                                        index_kinds[f_id as usize] |= index_kinds[i as usize];
                                    }
                                    repl[i as usize] = Some(first);
                                    changed = true;
                                    continue;
                                }
                            }
                            barriers.reset();
                        }
                        Effect::Writes => match write_kind(&self.funcs[f as usize]) {
                            WriteKind::Barrier => {
                                let mode = if args.len() == 2
                                    && self.int_k(args[0]).is_some_and(|(_, op)| op == 80)
                                {
                                    self.int_k(args[1]).map(|(_, m)| m)
                                } else {
                                    None
                                };
                                if passes & BARRIERS != 0
                                    && self.is_void(self.insts[i as usize].ty)
                                {
                                    if let (Some(prev), Some(m)) = (barriers.adj, mode)
                                        && (prev & m) == m
                                    {
                                        changed = true;
                                        continue;
                                    }
                                    if let Some(m) = mode {
                                        let next_pos = kept.len();
                                        barriers.rar = match barriers.rar {
                                            RarState::AfterAnchor {
                                                anchor_mode,
                                                saw_lds_load: true,
                                            } if (m & 9) != 0 && (anchor_mode & m) == m => {
                                                RarState::AfterMid {
                                                    anchor_mode,
                                                    mid_mode: m,
                                                    mid_pos: next_pos,
                                                    saw_lds_load: false,
                                                }
                                            }
                                            RarState::AfterMid {
                                                anchor_mode,
                                                mid_mode,
                                                mid_pos,
                                                saw_lds_load: true,
                                            } => {
                                                if (m & 9) == 9 && (m & mid_mode) == mid_mode {
                                                    kept[mid_pos] = u32::MAX;
                                                    dropped_kept = true;
                                                    changed = true;
                                                    if (anchor_mode & m) == m {
                                                        RarState::AfterMid {
                                                            anchor_mode,
                                                            mid_mode: m,
                                                            mid_pos: next_pos,
                                                            saw_lds_load: false,
                                                        }
                                                    } else {
                                                        RarState::AfterAnchor {
                                                            anchor_mode: m,
                                                            saw_lds_load: false,
                                                        }
                                                    }
                                                } else if (mid_mode & 9) == 9
                                                    && (m & 9) != 0
                                                    && (mid_mode & m) == m
                                                {
                                                    RarState::AfterMid {
                                                        anchor_mode: mid_mode,
                                                        mid_mode: m,
                                                        mid_pos: next_pos,
                                                        saw_lds_load: false,
                                                    }
                                                } else if (m & 9) == 9 {
                                                    RarState::AfterAnchor {
                                                        anchor_mode: m,
                                                        saw_lds_load: false,
                                                    }
                                                } else {
                                                    RarState::None
                                                }
                                            }
                                            _ if (m & 9) == 9 => RarState::AfterAnchor {
                                                anchor_mode: m,
                                                saw_lds_load: false,
                                            },
                                            _ => RarState::None,
                                        };
                                        barriers.adj = Some(m);
                                    } else {
                                        barriers.reset();
                                    }
                                } else {
                                    barriers.reset();
                                }
                                if passes & LOADS != 0 {
                                    let touches_lds = mode.is_none_or(|m| m & (1 | 8) != 0);
                                    let touches_uav = mode.is_none_or(|m| m & (1 | 2 | 4) != 0);
                                    if touches_lds {
                                        shared_const.clear();
                                        shared_dyn.clear();
                                        unknown_loads.clear();
                                        pending_const_stores.retain(|(pg, _), _| {
                                            self.globals[*pg as usize].space == 0
                                        });
                                        pending_dyn_stores.retain(|(pg, _, _), _| {
                                            self.globals[*pg as usize].space == 0
                                        });
                                    }
                                    if touches_uav {
                                        read_mem.clear();
                                    }
                                }
                            }
                            WriteKind::OutputOnly => {
                                barriers.on_non_lds_sink_store();
                            }
                            WriteKind::ResourceMemory => {
                                read_mem.clear();
                                let name = self.funcs[f as usize]
                                    .name
                                    .strip_prefix("dx.op.")
                                    .unwrap_or(&self.funcs[f as usize].name);
                                if name.starts_with("atomic") {
                                    barriers.reset();
                                } else {
                                    barriers.on_non_lds_sink_store();
                                }
                            }
                            WriteKind::All => {
                                let is_discard = self.funcs[f as usize]
                                    .name
                                    .strip_prefix("dx.op.")
                                    .unwrap_or(&self.funcs[f as usize].name)
                                    == "discard";
                                read_mem.clear();
                                read_lanes.clear();
                                shared_const.clear();
                                shared_dyn.clear();
                                unknown_loads.clear();
                                pending_const_stores.clear();
                                pending_dyn_stores.clear();
                                if !is_discard {
                                    priv_vals = PrivateVals::default();
                                }
                                barriers.reset();
                            }
                        },
                        Effect::Pure => {
                            if self.funcs[f as usize].attr != Some(Attr::ReadNone) {
                                barriers.reset();
                            }
                        }
                    },
                    Op::Phi(_) => barriers.reset(),
                    _ => {}
                }
                kept.push(i);
            }
            if passes & BARRIERS != 0 && matches!(self.blocks[b].term, Some(Term::Ret)) {
                match barriers.rar {
                    RarState::AfterMid {
                        mid_mode,
                        mid_pos,
                        saw_lds_load: true,
                        ..
                    } if (mid_mode & 1) != 0 && mid_mode & !(1 | 8) == 0 => {
                        kept[mid_pos] = u32::MAX;
                        dropped_kept = true;
                        changed = true;
                    }
                    RarState::TailBeforeRet { mid_pos } => {
                        kept[mid_pos] = u32::MAX;
                        dropped_kept = true;
                        changed = true;
                    }
                    _ => {}
                }
            }
            if dropped_kept {
                kept.retain(|&id| id != u32::MAX);
            }
            self.blocks[b].body = kept;
            if let Some(Term::CondBr(c, t, f)) = self.blocks[b].term {
                let c = known_bit(&facts, resolve(&repl, c));
                self.blocks[b].term = Some(Term::CondBr(c, t, f));
            }
            if passes & LOADS != 0
                && (!priv_vals.const_vals.is_empty() || !priv_vals.dyn_vals.is_empty())
                && tree.children[b].iter().any(|&c| tree.preds[c].len() == 1)
            {
                exit_private[b] = Some(priv_vals);
            }
            steps.push(Step::Leave(b, known_mark, learned));
            for &c in tree.children[b].iter().rev() {
                steps.push(Step::Enter(c));
            }
        }
        if !changed {
            return false;
        }
        self.rewrite_values(&repl);
        true
    }

    /// Whether a `dx.op.*` name is a pure value-only math intrinsic safe to
    /// execute speculatively (never accesses descriptors, resources, inputs,
    /// memory, or neighbor quad lanes, and never traps on any bit pattern).
    pub(super) fn is_speculatable_pure_call(&self, name: &str, args: &[V]) -> bool {
        let base = name.split('.').next().unwrap_or(name);
        let const_opcode = || match args.first() {
            Some(&V::Const(c)) => match self.consts.get(c as usize) {
                Some((_, Const::Int(op))) => Some(*op),
                _ => None,
            },
            _ => None,
        };
        match base {
            // Allow only pure per-lane math opcodes (6..=30); screen
            // derivatives (`DerivCoarseX/Y` = 83..=84, `DerivFineX/Y` = 85..=86)
            // read neighbor quad lanes and must not unwrap guarded operands.
            "unary" => matches!(const_opcode(), Some(6..=30)),
            // Allow only verified non-trapping `dx.op.binary` opcodes:
            // `FMax` (35), `FMin` (36), `IMax` (37), `IMin` (38), `UMax` (39), `UMin` (40).
            // Fail closed on any unknown or non-constant opcode.
            "binary" => matches!(const_opcode(), Some(35..=40)),
            "unaryBits"
            | "tertiary"
            | "quaternary"
            | "isSpecialFloat"
            | "legacyF16ToF32"
            | "legacyF32ToF16"
            | "bitcastI16toF16"
            | "bitcastF16toI16"
            | "makeDouble"
            | "splitDouble"
            | "dot2AddHalf"
            | "dot4AddPacked"
            | "dot2"
            | "dot3"
            | "dot4" => true,
            _ => false,
        }
    }

    /// Whether instruction `i` inside a loop is pure, non-trapping, and safe to
    /// hoist to the loop preheader (`guaranteed`: `i` executes on every entry
    /// to the loop with the exact same active lanes as the preheader, before
    /// any `dx.op.discard` or unknown side-effecting call).
    fn can_hoist(&self, effects: &[Effect], i: u32, guaranteed: bool) -> bool {
        match &self.insts[i as usize].op {
            Op::Bin(Bin::UDiv | Bin::URem, _, rhs) => {
                self.int_k(*rhs).is_some_and(|(_, k)| k != 0)
            }
            Op::Bin(Bin::SDiv, _, rhs) => self
                .int_k(*rhs)
                .is_some_and(|(bits, k)| k != 0 && signed(bits, k) != -1),
            Op::Bin(..)
            | Op::Cast(..)
            | Op::Cmp(..)
            | Op::Select(..)
            | Op::Extract(..)
            | Op::Gep(..) => true,
            Op::Load(p) => {
                self.class(effects, i) == Effect::Pure
                    && (guaranteed
                        || self.is_in_bounds_const_global_ptr(*p, self.insts[i as usize].ty))
            }
            Op::Call(f, args) => {
                if effects[*f as usize] != Effect::Pure {
                    return false;
                }
                if guaranteed {
                    return true;
                }
                let name = self.funcs[*f as usize].name.as_str();
                let name = name.strip_prefix("dx.op.").unwrap_or(name);
                self.is_speculatable_pure_call(name, args)
            }
            // A volatile load reads memory other lanes or groups write: never moved.
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) | Op::Phi(_) | Op::VolatileLoad(_) => false,
        }
    }

    /// Whether every operand of instruction `i` is defined outside the loop
    /// `in_loop` and dominates `dom_target`.
    fn operands_invariant(
        &self,
        i: u32,
        in_loop: &[bool],
        def_block: &[usize],
        idom: &[usize],
        dom_target: usize,
    ) -> bool {
        let mut ok = true;
        for_each_operand(&self.insts[i as usize].op, |v| {
            if let V::Inst(op) = v {
                let b = def_block[op as usize];
                if b == usize::MAX || in_loop[b] || !dominates(idom, b, dom_target) {
                    ok = false;
                }
            }
        });
        ok
    }

    /// Splits conditional entry edge `entry_pred -> header` into
    /// `entry_pred -> ph -> header`, updating header phis, `tree`, and outer
    /// loop memberships.
    fn split_preheader(
        &mut self,
        entry_pred: usize,
        header: usize,
        tree: &mut Tree,
        loops: &mut [NaturalLoop],
        cur_idx: usize,
    ) -> usize {
        let ph = self.new_block();
        self.blocks[ph].term = Some(Term::Br(header));
        match self.blocks[entry_pred].term {
            Some(Term::CondBr(c, t, f)) => {
                let t = if t == header { ph } else { t };
                let f = if f == header { ph } else { f };
                self.blocks[entry_pred].term = Some(Term::CondBr(c, t, f));
            }
            _ => unreachable!("split_preheader called on non-CondBr predecessor"),
        }
        for n in 0..self.blocks[header].phis.len() {
            let p = self.blocks[header].phis[n];
            if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
                for (_, from) in incoming {
                    if *from == entry_pred {
                        *from = ph;
                    }
                }
            }
        }
        tree.idom.push(entry_pred);
        tree.idom[header] = ph;
        tree.preds.push(vec![entry_pred]);
        for p in &mut tree.preds[header] {
            if *p == entry_pred {
                *p = ph;
            }
        }
        tree.children.push(vec![header]);
        for c in &mut tree.children[entry_pred] {
            if *c == header {
                *c = ph;
            }
        }
        if let Some(pos) = tree.order.iter().position(|&b| b == header) {
            tree.order.insert(pos, ph);
        }
        for (k, lp) in loops.iter_mut().enumerate() {
            let in_outer = k != cur_idx && lp.in_loop[entry_pred] && lp.in_loop[header];
            lp.in_loop.push(in_outer);
            if in_outer {
                lp.size += 1;
            }
        }
        ph
    }

    /// [`LICM`]: hoists pure, non-trapping loop-invariant instructions out of
    /// natural loops (innermost first) to their dominating preheader.
    fn licm(&mut self) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let effects = self.effects();
        let mut tree = self.dominator_tree();
        // Group all backedges `(latch -> header)` by header.
        let mut latches_by_header: HashMap<usize, Vec<usize>> = HashMap::new();
        for &b in &tree.order {
            for &s in successors(self.blocks[b].term).iter() {
                if dominates(&tree.idom, s, b) {
                    latches_by_header.entry(s).or_default().push(b);
                }
            }
        }
        if latches_by_header.is_empty() {
            return false;
        }
        let n_blocks = self.blocks.len();
        let mut loops: Vec<NaturalLoop> = Vec::with_capacity(latches_by_header.len());
        for (header, latches) in latches_by_header {
            if header == 0 {
                continue;
            }
            let mut in_loop = vec![false; n_blocks];
            in_loop[header] = true;
            let mut work = Vec::new();
            for latch in latches {
                if !in_loop[latch] {
                    in_loop[latch] = true;
                    work.push(latch);
                }
            }
            while let Some(b) = work.pop() {
                for &p in &tree.preds[b] {
                    if !in_loop[p] {
                        in_loop[p] = true;
                        work.push(p);
                    }
                }
            }
            let size = in_loop.iter().filter(|&&x| x).count();
            loops.push(NaturalLoop {
                header,
                in_loop,
                size,
            });
        }
        // Innermost loops first, deterministically ordered by header.
        loops.sort_by_key(|l| (l.size, l.header));

        let mut def_block = vec![usize::MAX; self.insts.len()];
        for &b in &tree.order {
            for &i in self.blocks[b].phis.iter().chain(&self.blocks[b].body) {
                def_block[i as usize] = b;
            }
        }

        let mut any_changed = false;
        for idx in 0..loops.len() {
            let header = loops[idx].header;
            let outside_preds: Vec<usize> = tree.preds[header]
                .iter()
                .copied()
                .filter(|&p| !loops[idx].in_loop[p])
                .collect();
            if outside_preds.len() != 1 {
                continue;
            }
            let entry_pred = outside_preds[0];
            let mut preheader = match self.blocks[entry_pred].term {
                Some(Term::Br(t)) if t == header => Some(entry_pred),
                Some(Term::CondBr(_, t, f)) if (t == header) != (f == header) => None,
                _ => continue,
            };

            // Blocks reached unconditionally from `header` along a single-pred /
            // single-succ `Term::Br` chain without any intervening
            // `WriteKind::All` call (e.g. `dx.op.discard`). Instructions in
            // these blocks (before any `WriteKind::All` in the block itself)
            // run on every loop entry with the exact same active lanes as the
            // preheader, preserving dynamic uniformity and preventing
            // speculation past conditional branches or discards.
            let mut guaranteed_blocks = vec![false; self.blocks.len()];
            let mut cur = header;
            loop {
                if guaranteed_blocks[cur] {
                    break;
                }
                guaranteed_blocks[cur] = true;
                let has_barrier_exit = self.blocks[cur].body.iter().any(|&inst_id| {
                    matches!(self.insts[inst_id as usize].op, Op::Call(f, _)
                        if effects[f as usize] == Effect::Writes
                            && write_kind(&self.funcs[f as usize]) == WriteKind::All)
                });
                if has_barrier_exit {
                    break;
                }
                match self.blocks[cur].term {
                    Some(Term::Br(next))
                        if loops[idx].in_loop[next]
                            && next != header
                            && tree.preds[next].len() == 1
                            && tree.preds[next][0] == cur =>
                    {
                        cur = next;
                    }
                    _ => break,
                }
            }
            let loop_blocks: Vec<usize> = tree
                .order
                .iter()
                .copied()
                .filter(|&b| loops[idx].in_loop[b])
                .collect();

            loop {
                let mut round_changed = false;
                for &b in &loop_blocks {
                    let mut guaranteed = guaranteed_blocks[b];
                    let body = std::mem::take(&mut self.blocks[b].body);
                    let mut kept = Vec::with_capacity(body.len());
                    for i in body {
                        if let Op::Call(f, _) = self.insts[i as usize].op
                            && effects[f as usize] == Effect::Writes
                            && write_kind(&self.funcs[f as usize]) == WriteKind::All
                        {
                            guaranteed = false;
                        }
                        let dom_target = preheader.unwrap_or(entry_pred);
                        if self.can_hoist(&effects, i, guaranteed)
                            && self.operands_invariant(
                                i,
                                &loops[idx].in_loop,
                                &def_block,
                                &tree.idom,
                                dom_target,
                            )
                        {
                            let ph = match preheader {
                                Some(ph) => ph,
                                None => {
                                    let ph = self.split_preheader(
                                        entry_pred,
                                        header,
                                        &mut tree,
                                        &mut loops,
                                        idx,
                                    );
                                    preheader = Some(ph);
                                    ph
                                }
                            };
                            self.blocks[ph].body.push(i);
                            def_block[i as usize] = ph;
                            round_changed = true;
                            any_changed = true;
                        } else {
                            kept.push(i);
                        }
                    }
                    self.blocks[b].body = kept;
                }
                if !round_changed {
                    break;
                }
            }
        }
        any_changed
    }

    /// [`FOLD`]: a branch on a constant goes one way. The side not taken
    /// loses the branching block's values at its joins, and so do the joins
    /// of blocks that nothing reaches any more. Returns whether a branch
    /// changed.
    fn prune(&mut self) -> bool {
        let mut changed = false;
        for b in 0..self.blocks.len() {
            let Some(Term::CondBr(c, t, f)) = self.blocks[b].term else {
                continue;
            };
            // Both sides one block: two edges into it, left as they are.
            if t == f {
                continue;
            }
            let Some((_, k)) = self.int_k(c) else {
                continue;
            };
            let (taken, not) = if k != 0 { (t, f) } else { (f, t) };
            self.blocks[b].term = Some(Term::Br(taken));
            changed = true;
            for n in 0..self.blocks[not].phis.len() {
                let p = self.blocks[not].phis[n];
                if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
                    incoming.retain(|&(_, from)| from != b);
                }
            }
        }
        if !changed {
            return false;
        }
        let reached = self.reached();
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for (_, blk) in blocks.iter().enumerate().filter(|(b, _)| reached[*b]) {
            for &p in &blk.phis {
                if let Op::Phi(incoming) = &mut insts[p as usize].op {
                    incoming.retain(|&(_, from)| reached[from]);
                }
            }
        }
        true
    }

    /// [`FOLD`]: collapses nested `select` chains and factors common outer
    /// `select`/`and`/`or` operations out of `select` arms so duplicated
    /// per-lane guard trees shrink and expose CSE opportunities in `merge()`.
    ///
    /// Ported from VODKA v0.6.3 (GPL-3.0-or-later).
    fn simplify_select_trees(&mut self) -> bool {
        let mut any_changed = false;
        let i1_ty = self.int(1);
        for _ in 0..4 {
            let reached = self.reached();
            let mut uses = vec![0u32; self.insts.len()];
            for (b, blk) in self.blocks.iter().enumerate() {
                if !reached[b] {
                    continue;
                }
                for &id in blk.phis.iter().chain(&blk.body) {
                    for_each_operand(&self.insts[id as usize].op, |v| {
                        if let V::Inst(u) = v {
                            uses[u as usize] += 1;
                        }
                    });
                }
                if let Some(Term::CondBr(V::Inst(u), _, _)) = blk.term {
                    uses[u as usize] += 1;
                }
            }
            let mut round_changed = false;
            let num_blocks = self.blocks.len();
            for b in 0..num_blocks {
                if !reached[b] || self.blocks[b].body.is_empty() {
                    continue;
                }
                let old_body = std::mem::take(&mut self.blocks[b].body);
                let mut new_body = Vec::with_capacity(old_body.len());
                for i in old_body {
                    let ty = self.insts[i as usize].ty;
                    if let Op::Select(c, t, f) = self.insts[i as usize].op {
                        // 1. `select(c1, select(c2, a, b), b)` -> `select(c1 & c2, a, b)`
                        if let V::Inst(ti) = t
                            && c != t
                            && uses[ti as usize] == 1
                            && let Op::Select(c2, a, b_arm) = self.insts[ti as usize].op
                            && b_arm == f
                        {
                            let m_id = self.insts.len() as u32;
                            self.insts.push(Inst {
                                ty: i1_ty,
                                op: Op::Bin(Bin::And, c, c2),
                            });
                            uses.push(1);
                            uses[ti as usize] = 0;
                            self.insts[i as usize].op = Op::Select(V::Inst(m_id), a, f);
                            new_body.push(m_id);
                            new_body.push(i);
                            round_changed = true;
                            continue;
                        }
                        // 2. `select(c1, a, select(c2, a, b))` -> `select(c1 | c2, a, b)`
                        if let V::Inst(fi) = f
                            && c != f
                            && uses[fi as usize] == 1
                            && let Op::Select(c2, a, b_arm) = self.insts[fi as usize].op
                            && a == t
                        {
                            let m_id = self.insts.len() as u32;
                            self.insts.push(Inst {
                                ty: i1_ty,
                                op: Op::Bin(Bin::Or, c, c2),
                            });
                            uses.push(1);
                            uses[fi as usize] = 0;
                            self.insts[i as usize].op = Op::Select(V::Inst(m_id), t, b_arm);
                            new_body.push(m_id);
                            new_body.push(i);
                            round_changed = true;
                            continue;
                        }
                        // 3. `select(c1, or(c2, x), x)` (i1) -> `or(c1 & c2, x)`
                        if ty == i1_ty
                            && let V::Inst(ti) = t
                            && c != t
                            && uses[ti as usize] == 1
                            && let Op::Bin(Bin::Or, oa, ob) = self.insts[ti as usize].op
                            && (oa == f || ob == f)
                        {
                            let c2 = if oa == f { ob } else { oa };
                            let m_id = self.insts.len() as u32;
                            self.insts.push(Inst {
                                ty: i1_ty,
                                op: Op::Bin(Bin::And, c, c2),
                            });
                            uses.push(1);
                            uses[ti as usize] = 0;
                            self.insts[i as usize].op = Op::Bin(Bin::Or, V::Inst(m_id), f);
                            new_body.push(m_id);
                            new_body.push(i);
                            round_changed = true;
                            continue;
                        }
                        // 4. Factor identical outer select/and/or out of both arms when at least
                        //    one arm is single-use (net instruction count <= 0 and exposes CSE):
                        //    `select(c, op(k, a), op(k, b))` -> `op(k, select(c, a, b))`
                        if let (V::Inst(ti), V::Inst(fi)) = (t, f)
                            && ti != fi
                            && (uses[ti as usize] == 1 || uses[fi as usize] == 1)
                        {
                            let factored = match (
                                self.insts[ti as usize].op.clone(),
                                self.insts[fi as usize].op.clone(),
                            ) {
                                (Op::Select(d1, a1, b1), Op::Select(d2, a2, b2)) if d1 == d2 => {
                                    if a1 == a2 {
                                        Some((Op::Select(c, b1, b2), true, d1, a1))
                                    } else if b1 == b2 {
                                        Some((Op::Select(c, a1, a2), false, d1, b1))
                                    } else {
                                        None
                                    }
                                }
                                _ => None,
                            };
                            if let Some((inner_op, shared_true, d1, k)) = factored {
                                let s_id = self.insts.len() as u32;
                                self.insts.push(Inst { ty, op: inner_op });
                                uses.push(1);
                                uses[ti as usize] = uses[ti as usize].saturating_sub(1);
                                uses[fi as usize] = uses[fi as usize].saturating_sub(1);
                                self.insts[i as usize].op = if shared_true {
                                    Op::Select(d1, k, V::Inst(s_id))
                                } else {
                                    Op::Select(d1, V::Inst(s_id), k)
                                };
                                new_body.push(s_id);
                                new_body.push(i);
                                round_changed = true;
                                continue;
                            }
                            if self.int_bits(ty).is_some()
                                && let (Op::Bin(bop1, a1, b1), Op::Bin(bop2, a2, b2)) = (
                                    self.insts[ti as usize].op.clone(),
                                    self.insts[fi as usize].op.clone(),
                                )
                                && bop1 == bop2
                                && matches!(bop1, Bin::And | Bin::Or)
                            {
                                let shared = if a1 == a2 {
                                    Some((a1, b1, b2))
                                } else if a1 == b2 {
                                    Some((a1, b1, a2))
                                } else if b1 == a2 {
                                    Some((b1, a1, b2))
                                } else if b1 == b2 {
                                    Some((b1, a1, a2))
                                } else {
                                    None
                                };
                                if let Some((k, o1, o2)) = shared {
                                    let s_id = self.insts.len() as u32;
                                    self.insts.push(Inst {
                                        ty,
                                        op: Op::Select(c, o1, o2),
                                    });
                                    uses.push(1);
                                    uses[ti as usize] = uses[ti as usize].saturating_sub(1);
                                    uses[fi as usize] = uses[fi as usize].saturating_sub(1);
                                    self.insts[i as usize].op = Op::Bin(bop1, k, V::Inst(s_id));
                                    new_body.push(s_id);
                                    new_body.push(i);
                                    round_changed = true;
                                    continue;
                                }
                            }
                        }
                    }
                    new_body.push(i);
                }
                self.blocks[b].body = new_body;
            }
            if !round_changed {
                break;
            }
            any_changed = true;
        }
        any_changed
    }

    /// Folds small two-arm diamonds (such as `in_heap` view-shift diamonds
    /// leaving only `extractvalue` or `slt(entry, 0)` joins) into branchless
    /// `select`s (OceanDrive 73a5cfdb78 / VODKA v0.6.3, GPL-3.0-or-later).
    fn fold_simple_diamonds(&mut self) -> bool {
        let mut any_changed = false;
        for _ in 0..8 {
            if self.blocks.len() < 3 {
                break;
            }
            let reached = self.reached();
            let mut incoming_edges = vec![0usize; self.blocks.len()];
            for (b, block) in self.blocks.iter().enumerate() {
                if !reached[b] {
                    continue;
                }
                for &to in successors(block.term).iter() {
                    incoming_edges[to] += 1;
                }
            }
            let mut touched = vec![false; self.blocks.len()];
            let mut repl = vec![None; self.insts.len()];
            let mut changed = false;

            for entry in 0..self.blocks.len() {
                if !reached[entry] || touched[entry] {
                    continue;
                }
                let Some(Term::CondBr(cond, t, f)) = self.blocks[entry].term else {
                    continue;
                };
                if t == f {
                    continue;
                }
                let is_arm = |b: usize, m: usize, incoming: &[usize], touched: &[bool]| {
                    b != 0
                        && b != entry
                        && b != m
                        && !touched[b]
                        && incoming[b] == 1
                        && self.blocks[b].phis.is_empty()
                        && matches!(self.blocks[b].term, Some(Term::Br(x)) if x == m)
                };

                let Some(Term::Br(m)) = self.blocks[t].term else {
                    continue;
                };
                if m == 0
                    || m == entry
                    || touched[m]
                    || !is_arm(t, m, &incoming_edges, &touched)
                    || !is_arm(f, m, &incoming_edges, &touched)
                {
                    continue;
                }

                let pure_inst = |i: u32| {
                    matches!(
                        &self.insts[i as usize].op,
                        Op::Extract(..) | Op::Cast(..) | Op::Cmp(..) | Op::Select(..)
                    ) || matches!(
                        &self.insts[i as usize].op,
                        Op::Bin(op, ..)
                            if !matches!(op, Bin::SDiv | Bin::UDiv | Bin::URem)
                    )
                };
                let tb = &self.blocks[t].body;
                let fb = &self.blocks[f].body;
                if tb.len() + fb.len() > 4
                    || !tb.iter().all(|&i| pure_inst(i))
                    || !fb.iter().all(|&i| pure_inst(i))
                {
                    continue;
                }
                let has_extract = tb
                    .iter()
                    .chain(fb.iter())
                    .any(|&i| matches!(self.insts[i as usize].op, Op::Extract(..)));
                let is_in_heap_cmp = matches!(
                    self.op_of(cond),
                    Some(&Op::Cmp(pred::SLT, _, zero)) if self.int_k(zero) == Some((32, 0))
                );
                if !has_extract && !is_in_heap_cmp {
                    continue;
                }

                let mut phi_pairs = Vec::with_capacity(self.blocks[m].phis.len());
                let mut phis_ok = true;
                for &p in &self.blocks[m].phis {
                    let Op::Phi(incoming) = &self.insts[p as usize].op else {
                        phis_ok = false;
                        break;
                    };
                    let vt = incoming
                        .iter()
                        .rfind(|&&(_, from)| from == t)
                        .map(|&(v, _)| v);
                    let vf = incoming
                        .iter()
                        .rfind(|&&(_, from)| from == f)
                        .map(|&(v, _)| v);
                    let (Some(vt), Some(vf)) = (vt, vf) else {
                        phis_ok = false;
                        break;
                    };
                    let ty = self.insts[p as usize].ty;
                    let select_legal = matches!(
                        self.types[ty.0 as usize],
                        TypeDef::Int(_) | TypeDef::Float | TypeDef::Double
                    );
                    if vt != vf && !select_legal {
                        phis_ok = false;
                        break;
                    }
                    phi_pairs.push((p, vt, vf));
                }
                if !phis_ok {
                    continue;
                }

                let arm_t = std::mem::take(&mut self.blocks[t]);
                self.blocks[entry].body.extend(arm_t.body);
                let arm_f = std::mem::take(&mut self.blocks[f]);
                self.blocks[entry].body.extend(arm_f.body);
                touched[t] = true;
                touched[f] = true;

                let mut remaining_phis = Vec::new();
                for (p, vt, vf) in phi_pairs {
                    let sel = if vt == vf {
                        vt
                    } else {
                        self.select(entry, cond, vt, vf)
                    };
                    let Op::Phi(incoming) = &mut self.insts[p as usize].op else {
                        unreachable!()
                    };
                    incoming.retain(|&(_, from)| reached[from] && from != t && from != f);
                    if incoming.is_empty() {
                        repl[p as usize] = Some(sel);
                    } else {
                        incoming.push((sel, entry));
                        remaining_phis.push(p);
                    }
                }
                self.blocks[m].phis = remaining_phis;
                self.blocks[entry].term = Some(Term::Br(m));
                incoming_edges[m] = incoming_edges[m].saturating_sub(1);
                touched[entry] = true;
                touched[m] = true;
                changed = true;
            }

            if !changed {
                break;
            }
            any_changed = true;
            if repl.iter().any(Option::is_some) {
                repl.resize(self.insts.len(), None);
                self.rewrite_values(&repl);
            }
        }
        any_changed
    }

    /// [`FOLD`]: simplifies the reachable CFG in O(N) time by folding
    /// same-target conditional branches (`CondBr(_, t, t)` -> `Br(t)`),
    /// coalescing single-predecessor unconditional chains (`a: Br(b)` into `a`),
    /// and path-compressed threading of empty phi-free trampolines
    /// (VODKA v0.6.3 / `larpcity/larp#3758`, preserving VIctory's RDNA4
    /// `getDimensions` block-split guard).
    fn simplify_cfg(&mut self, reached: Option<Vec<bool>>) -> bool {
        let n = self.blocks.len();
        if n <= 1 {
            return false;
        }
        let mut reached = reached.unwrap_or_else(|| self.reached());
        let mut pred_count = vec![0usize; n];
        for b in 0..n {
            if !reached[b] {
                continue;
            }
            for &s in successors(self.blocks[b].term).iter() {
                pred_count[s] += 1;
            }
        }
        let resolve_opt = |repl: &[Option<V>], v: V| -> V {
            if repl.is_empty() {
                v
            } else {
                resolve(repl, v)
            }
        };
        let mut repl: Vec<Option<V>> = Vec::new();
        let mut phi_marks = vec![0u32; self.insts.len()];
        let mut phi_gen = 0u32;
        let mut any_changed = false;
        let mut any_phi_replaced = false;

        loop {
            let mut round = false;

            // 1. Fold `CondBr(_, t, t)` -> `Br(t)` when every phi in `t`
            // agrees on a single incoming value for `b`.
            for b in 0..n {
                if !reached[b] {
                    continue;
                }
                let Some(Term::CondBr(_, t, f)) = self.blocks[b].term else {
                    continue;
                };
                if t != f {
                    continue;
                }
                let mut can_fold = true;
                for &p in &self.blocks[t].phis {
                    let Op::Phi(incoming) = &self.insts[p as usize].op else {
                        can_fold = false;
                        break;
                    };
                    let mut vals = incoming
                        .iter()
                        .filter(|&&(_, from)| from == b)
                        .map(|&(v, _)| resolve_opt(&repl, v));
                    if let Some(first) = vals.next()
                        && !vals.all(|v| v == first)
                    {
                        can_fold = false;
                        break;
                    }
                }
                if !can_fold {
                    continue;
                }
                for &p in &self.blocks[t].phis {
                    if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
                        let mut kept_one = false;
                        incoming.retain(|&(_, from)| {
                            if from == b {
                                if kept_one {
                                    return false;
                                }
                                kept_one = true;
                            }
                            true
                        });
                    }
                }
                self.blocks[b].term = Some(Term::Br(t));
                pred_count[t] -= 1;
                round = true;
                any_changed = true;
            }

            // 2. Coalesce single-predecessor unconditional fallthrough `a -> b`.
            for a in 0..n {
                if !reached[a] {
                    continue;
                }
                while let Some(Term::Br(b)) = self.blocks[a].term {
                    if b == 0 || b == a || pred_count[b] != 1 {
                        break;
                    }
                    // Keep the block split emitted after a buffer `getDimensions`
                    // (`descriptor_data.rs`): AMD's compiler (`amdxc64.dll`, RDNA4)
                    // crashes when `getDimensions` and the indexed load using it
                    // share a block (`dims_tests.rs`).
                    if self.blocks[a].body.iter().any(|&i| {
                        matches!(
                            &self.insts[i as usize].op,
                            Op::Call(f, _) if self.funcs[*f as usize].name == "dx.op.getDimensions"
                        )
                    }) {
                        break;
                    }
                    let mut phi_vals: Vec<(u32, V)> = Vec::new();
                    let mut ok = true;
                    if !self.blocks[b].phis.is_empty() {
                        phi_gen += 1;
                        for &pid in &self.blocks[b].phis {
                            phi_marks[pid as usize] = phi_gen;
                        }
                    }
                    for &p in &self.blocks[b].phis {
                        let Op::Phi(incoming) = &self.insts[p as usize].op else {
                            ok = false;
                            break;
                        };
                        let mut from_a = incoming
                            .iter()
                            .filter(|&&(_, from)| from == a)
                            .map(|&(v, _)| resolve_opt(&repl, v));
                        let Some(first) = from_a.next() else {
                            ok = false;
                            break;
                        };
                        if !from_a.all(|v| v == first) {
                            ok = false;
                            break;
                        }
                        if let V::Inst(id) = first
                            && phi_marks[id as usize] == phi_gen
                        {
                            ok = false;
                            break;
                        }
                        phi_vals.push((p, first));
                    }
                    if !ok {
                        break;
                    }
                    if !phi_vals.is_empty() && repl.is_empty() {
                        repl.resize(self.insts.len(), None);
                    }
                    for (p, v) in phi_vals {
                        repl[p as usize] = Some(v);
                        any_phi_replaced = true;
                    }
                    let b_body = std::mem::take(&mut self.blocks[b].body);
                    let b_term = self.blocks[b].term.take();
                    self.blocks[b].phis.clear();
                    self.blocks[a].body.extend(b_body);
                    self.blocks[a].term = b_term;
                    reached[b] = false;
                    pred_count[b] = 0;

                    let succs = successors(b_term);
                    for (idx, &s) in succs.iter().enumerate() {
                        if succs[..idx].contains(&s) {
                            continue;
                        }
                        for &q in &self.blocks[s].phis {
                            if let Op::Phi(incoming) = &mut self.insts[q as usize].op {
                                for (_, from) in incoming.iter_mut() {
                                    if *from == b {
                                        *from = a;
                                    }
                                }
                            }
                        }
                    }
                    round = true;
                    any_changed = true;
                }
            }

            // 3. Thread jumps through empty phi-free trampolines in O(N).
            let mut thread_next = vec![None; n];
            for e in 1..n {
                if reached[e]
                    && self.blocks[e].phis.is_empty()
                    && self.blocks[e].body.is_empty()
                    && let Some(Term::Br(t)) = self.blocks[e].term
                    && t != 0
                    && t != e
                    && self.blocks[t].phis.is_empty()
                {
                    thread_next[e] = Some(t);
                }
            }
            let mut state = vec![0u8; n];
            state[0] = 2;
            let mut dest: Vec<usize> = (0..n).collect();
            let mut stack: Vec<usize> = Vec::new();
            for start in 1..n {
                if state[start] != 0 || thread_next[start].is_none() {
                    state[start] = 2;
                    continue;
                }
                stack.clear();
                let mut cur = start;
                let final_dest = loop {
                    if state[cur] == 2 {
                        break dest[cur];
                    }
                    if state[cur] == 1 {
                        let cyc_start = stack
                            .iter()
                            .position(|&b| b == cur)
                            .expect("cycle node on stack");
                        let rep = stack[cyc_start..]
                            .iter()
                            .copied()
                            .min_by_key(|&b| (pred_count[b] <= 1, b))
                            .expect("non-empty cycle");
                        if let Some(old_next) = thread_next[rep].take() {
                            self.blocks[rep].term = Some(Term::Br(rep));
                            pred_count[old_next] -= 1;
                            pred_count[rep] += 1;
                            round = true;
                            any_changed = true;
                        }
                        break rep;
                    }
                    if let Some(nxt) = thread_next[cur] {
                        state[cur] = 1;
                        stack.push(cur);
                        cur = nxt;
                    } else {
                        state[cur] = 2;
                        dest[cur] = cur;
                        break cur;
                    }
                };
                for b in stack.drain(..) {
                    state[b] = 2;
                    dest[b] = final_dest;
                }
            }

            let can_single_thread = |arm: usize, target: usize, pred_count: &[usize]| -> bool {
                if arm == target || !reached[target] || pred_count[target] != 1 {
                    return false;
                }
                let mut cur = arm;
                let mut steps = 0usize;
                while cur != target {
                    if pred_count[cur] != 1 || steps >= n {
                        return false;
                    }
                    let Some(nxt) = thread_next[cur] else {
                        return false;
                    };
                    cur = nxt;
                    steps += 1;
                }
                true
            };

            for p in 0..n {
                if !reached[p] || thread_next[p].is_some() {
                    continue;
                }
                match self.blocks[p].term {
                    Some(Term::Br(dst)) => {
                        let ta = dest[dst];
                        if ta != dst {
                            self.blocks[p].term = Some(Term::Br(ta));
                            pred_count[dst] -= 1;
                            pred_count[ta] += 1;
                            round = true;
                            any_changed = true;
                        }
                    }
                    Some(Term::CondBr(c, a, b)) => {
                        let (ta, tb) = (dest[a], dest[b]);
                        if ta == tb && self.blocks[ta].phis.is_empty() {
                            self.blocks[p].term = Some(Term::Br(ta));
                            pred_count[a] -= 1;
                            pred_count[b] -= 1;
                            pred_count[ta] += 1;
                            round = true;
                            any_changed = true;
                        } else if ta != tb {
                            let mut na = a;
                            let mut nb = b;
                            let mut term_changed = false;
                            if a != ta && can_single_thread(a, ta, &pred_count) {
                                na = ta;
                                pred_count[a] -= 1;
                                pred_count[ta] += 1;
                                term_changed = true;
                            }
                            if b != tb && can_single_thread(b, tb, &pred_count) {
                                nb = tb;
                                pred_count[b] -= 1;
                                pred_count[tb] += 1;
                                term_changed = true;
                            }
                            if term_changed {
                                self.blocks[p].term = Some(Term::CondBr(c, na, nb));
                                round = true;
                                any_changed = true;
                            }
                        }
                    }
                    _ => {}
                }
            }

            let reap_dead_trampolines = |blocks: &mut [super::Block],
                                         reached: &mut [bool],
                                         pred_count: &mut [usize],
                                         thread_next: &[Option<usize>],
                                         round: &mut bool,
                                         any_changed: &mut bool| {
                let mut dead_q = Vec::new();
                for e in 1..n {
                    if reached[e] && pred_count[e] == 0 && thread_next[e].is_some() {
                        dead_q.push(e);
                    }
                }
                let mut qi = 0;
                while qi < dead_q.len() {
                    let e = dead_q[qi];
                    qi += 1;
                    if !reached[e] {
                        continue;
                    }
                    if let Some(Term::Br(nxt)) = blocks[e].term {
                        reached[e] = false;
                        blocks[e].term = None;
                        pred_count[nxt] -= 1;
                        if reached[nxt] && pred_count[nxt] == 0 && thread_next[nxt].is_some() {
                            dead_q.push(nxt);
                        }
                        *round = true;
                        *any_changed = true;
                    }
                }
            };

            reap_dead_trampolines(
                &mut self.blocks,
                &mut reached,
                &mut pred_count,
                &thread_next,
                &mut round,
                &mut any_changed,
            );

            for e in 1..n {
                if !reached[e] || thread_next[e].is_none() {
                    continue;
                }
                if let Some(Term::Br(dst)) = self.blocks[e].term {
                    let ta = dest[dst];
                    if ta != dst {
                        self.blocks[e].term = Some(Term::Br(ta));
                        pred_count[dst] -= 1;
                        pred_count[ta] += 1;
                        round = true;
                        any_changed = true;
                    }
                }
            }

            reap_dead_trampolines(
                &mut self.blocks,
                &mut reached,
                &mut pred_count,
                &thread_next,
                &mut round,
                &mut any_changed,
            );

            if !round {
                break;
            }
        }

        if any_phi_replaced {
            for b in 0..n {
                if !reached[b] {
                    continue;
                }
                if let Some(Term::CondBr(c, t, f)) = self.blocks[b].term {
                    self.blocks[b].term = Some(Term::CondBr(resolve(&repl, c), t, f));
                }
            }
            let (blocks, insts) = (&self.blocks, &mut self.insts);
            for (b, blk) in blocks.iter().enumerate() {
                if !reached[b] {
                    continue;
                }
                for &i in blk.phis.iter().chain(&blk.body) {
                    map_operands(&mut insts[i as usize].op, |v| resolve(&repl, v));
                }
            }
        }

        any_changed
    }

    /// Whether instruction `i` must stay whatever reads it.
    fn has_effect(&self, effects: &[Effect], i: u32) -> bool {
        match &self.insts[i as usize].op {
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => true,
            Op::Call(f, _) => {
                effects
                    .get(*f as usize)
                    .copied()
                    .unwrap_or_else(|| effect(&self.funcs[*f as usize]))
                    == Effect::Writes
            }
            _ => false,
        }
    }

    /// Removes dead instructions and phis from reachable blocks and empties
    /// unreachable blocks (leaving function/global tables to [`Self::drop_dead`]).
    fn drop_dead_insts(&mut self) -> Vec<bool> {
        let effects = self.effects();
        let reached = self.reached();
        // Strip incoming edges from unreachable predecessors on every reachable
        // phi BEFORE liveness marking (`V3.1f`): otherwise a live phi can mark
        // an instruction defined in an unreachable block live, and `bitcode.rs`
        // later panics after unreachable blocks are emptied.
        for b in 0..self.blocks.len() {
            if !reached[b] {
                continue;
            }
            for n in 0..self.blocks[b].phis.len() {
                let p = self.blocks[b].phis[n];
                if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
                    incoming.retain(|&(_, from)| from < reached.len() && reached[from]);
                }
            }
        }
        let mut live = vec![false; self.insts.len()];
        let mut work: Vec<u32> = Vec::new();
        let mark = |live: &mut [bool], work: &mut Vec<u32>, v: V| {
            if let V::Inst(i) = v
                && !live[i as usize]
            {
                live[i as usize] = true;
                work.push(i);
            }
        };
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in &blk.body {
                if self.has_effect(&effects, i) {
                    mark(&mut live, &mut work, V::Inst(i));
                }
            }
            if let Some(Term::CondBr(c, ..)) = blk.term {
                mark(&mut live, &mut work, c);
            }
        }
        while let Some(i) = work.pop() {
            for_each_operand(&self.insts[i as usize].op, |v| {
                mark(&mut live, &mut work, v)
            });
        }
        for (b, blk) in self.blocks.iter_mut().enumerate() {
            if reached[b] {
                blk.body.retain(|&i| live[i as usize]);
                blk.phis.retain(|&i| live[i as usize]);
            } else {
                blk.body.clear();
                blk.phis.clear();
            }
        }
        reached
    }

    /// [`LOADS`]: merges provably non-wrapping contiguous (or 1-dword-gap)
    /// raw-buffer SRV `rawBufferLoad` calls in the same block and memory region
    /// (up to 4 dwords, `mask = 1/3/7`) into a single wide load placed at the
    /// earliest load in the run.
    ///
    /// Ported from VODKA v0.6.3 (GPL-3.0-or-later), strictly using provably
    /// non-wrapping address splitting and verifying 4-byte lane alignment.
    fn coalesce_raw_loads(&mut self) -> bool {
        let reached = self.reached();
        let mut repl_extract: FxHashMap<(u32, u32), (V, u32)> = FxHashMap::default();
        let mut only_extract_uses = vec![true; self.insts.len()];
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &p in &blk.phis {
                for_each_operand(&self.insts[p as usize].op, |v| {
                    if let V::Inst(id) = v {
                        only_extract_uses[id as usize] = false;
                    }
                });
            }
            for &id in &blk.body {
                if matches!(self.insts[id as usize].op, Op::Extract(V::Inst(_), 0..=3)) {
                    continue;
                }
                for_each_operand(&self.insts[id as usize].op, |v| {
                    if let V::Inst(src) = v {
                        only_extract_uses[src as usize] = false;
                    }
                });
            }
            if let Some(Term::CondBr(V::Inst(id), _, _)) = blk.term {
                only_extract_uses[id as usize] = false;
            }
        }
        let effects = self.effects();
        let i32_ty = self.int(32);
        let mut def_block = vec![usize::MAX; self.insts.len()];
        let mut def_pos = vec![usize::MAX; self.insts.len()];
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &p in &blk.phis {
                def_block[p as usize] = b;
            }
            for (pos, &id) in blk.body.iter().enumerate() {
                def_block[id as usize] = b;
                def_pos[id as usize] = pos;
            }
        }
        let is_before = |v: V, b: usize, pos: usize| -> bool {
            let V::Inst(id) = v else {
                return true;
            };
            (id as usize) < def_block.len()
                && (def_block[id as usize] != b || def_pos[id as usize] < pos)
        };

        #[derive(Clone)]
        struct Candidate {
            pos: usize,
            inst: u32,
            handle: V,
            terms: Vec<V>,
            clamped_2gb: bool,
            off: u32,
            width: u32,
            addr: V,
        }

        let mut any_changed = false;
        let num_blocks = self.blocks.len();
        for b in 0..num_blocks {
            if !reached[b] {
                continue;
            }
            let body_len = self.blocks[b].body.len();
            let mut region_id = 0usize;
            let mut by_key: BTreeMap<(usize, V, Vec<V>, bool, u32, V), Vec<Candidate>> =
                BTreeMap::new();
            for pos in 0..body_len {
                let id = self.blocks[b].body[pos];
                if self.class(&effects, id) == Effect::Writes {
                    region_id += 1;
                    continue;
                }
                let Some((f, args, _)) = self.raw_srv_load(id) else {
                    continue;
                };
                if !only_extract_uses[id as usize] {
                    continue;
                }
                let [_, handle, index, elem_off, mask_v, align_v] = args else {
                    continue;
                };
                if !self.undef_value(*elem_off) || self.undef_value(*index) {
                    continue;
                }
                if !self
                    .int_k(*align_v)
                    .is_some_and(|(bits, k)| bits == 32 && k >= 4)
                {
                    continue;
                }
                let Some((8, mask_bits)) = self.int_k(*mask_v) else {
                    continue;
                };
                let width = match mask_bits {
                    1 => 1,
                    3 => 2,
                    7 => 3,
                    _ => continue,
                };
                let (terms, off, clamped_2gb) = self.raw_load_terms_offset(*index);
                if terms.is_empty() && off % 4 != 0 {
                    continue;
                }
                if !terms.is_empty() && off >= 0x1000_0000 {
                    continue;
                }
                by_key
                    .entry((region_id, *handle, terms.clone(), clamped_2gb, f, *align_v))
                    .or_default()
                    .push(Candidate {
                        pos,
                        inst: id,
                        handle: *handle,
                        terms,
                        clamped_2gb,
                        off,
                        width,
                        addr: *index,
                    });
            }
            if by_key.is_empty() {
                continue;
            }
            let mut removed = vec![false; body_len];
            let mut insertions: Vec<(usize, u32)> = Vec::new();
            for (_, mut cands) in by_key {
                if cands.len() < 2 {
                    continue;
                }
                cands.sort_by_key(|c| (c.off, c.pos));
                let mut i = 0;
                while i < cands.len() {
                    let run_start = cands[i].off;
                    let mut run = vec![cands[i].clone()];
                    let mut cur_end = run_start.saturating_add(4 * cands[i].width);
                    let mut j = i + 1;
                    while j < cands.len() && cur_end - run_start < 16 {
                        if let Some(new_end) = cands[j].off.checked_add(4 * cands[j].width)
                            && cands[j].off >= cur_end
                            && cands[j].off <= cur_end + 4
                            && (cands[j].off - run_start) % 4 == 0
                            && new_end - run_start <= 16
                        {
                            cur_end = new_end;
                            run.push(cands[j].clone());
                            j += 1;
                        } else if cands[j].off < cur_end {
                            j += 1;
                        } else {
                            break;
                        }
                    }
                    let total_dwords = (cur_end - run_start) / 4;
                    i = if run.len() >= 2 { j } else { i + 1 };
                    if run.len() < 2 {
                        continue;
                    }
                    let first_pos = run.iter().map(|c| c.pos).min().unwrap();
                    let min_cand = &run[0];
                    if !is_before(min_cand.handle, b, first_pos) {
                        continue;
                    }
                    if !min_cand
                        .terms
                        .iter()
                        .all(|&t| is_before(t, b, first_pos))
                    {
                        continue;
                    }
                    let wide_mask = self.i8(((1u32 << total_dwords) - 1) as u8);
                    let wide_addr = if is_before(min_cand.addr, b, first_pos) {
                        min_cand.addr
                    } else if !min_cand.terms.is_empty() {
                        let mut acc = min_cand.terms[0];
                        for &t in &min_cand.terms[1..] {
                            let add_id = self.insts.len() as u32;
                            self.insts.push(Inst {
                                ty: i32_ty,
                                op: Op::Bin(Bin::Add, acc, t),
                            });
                            insertions.push((first_pos, add_id));
                            acc = V::Inst(add_id);
                        }
                        if min_cand.off != 0 {
                            let off_c = self.i32(min_cand.off);
                            let add_id = self.insts.len() as u32;
                            self.insts.push(Inst {
                                ty: i32_ty,
                                op: Op::Bin(Bin::Add, acc, off_c),
                            });
                            insertions.push((first_pos, add_id));
                            acc = V::Inst(add_id);
                        }
                        if min_cand.clamped_2gb {
                            let sig = self.func_ty(i32_ty, vec![i32_ty; 3]);
                            let V::Func(bin_f) = self.function(
                                "dx.op.binary.i32",
                                sig,
                                Some(Attr::ReadNone),
                                false,
                            ) else {
                                unreachable!()
                            };
                            let k40 = self.i32(40);
                            let k_limit = self.i32(0x7fff_ffc0);
                            let umin_id = self.insts.len() as u32;
                            self.insts.push(Inst {
                                ty: i32_ty,
                                op: Op::Call(bin_f, vec![k40, acc, k_limit]),
                            });
                            insertions.push((first_pos, umin_id));
                            acc = V::Inst(umin_id);
                        }
                        acc
                    } else {
                        continue;
                    };

                    if let Op::Call(_, ref mut args) = self.insts[min_cand.inst as usize].op {
                        args[2] = wide_addr;
                        args[4] = wide_mask;
                    }
                    if min_cand.pos != first_pos {
                        removed[min_cand.pos] = true;
                        insertions.push((first_pos, min_cand.inst));
                    }
                    let wide_v = V::Inst(min_cand.inst);
                    for c in &run {
                        let lane_base = (c.off - run_start) / 4;
                        if c.inst != min_cand.inst {
                            removed[c.pos] = true;
                        }
                        for k in 0..c.width {
                            let dst_lane = lane_base + k;
                            if !(c.inst == min_cand.inst && dst_lane == k) {
                                repl_extract.insert((c.inst, k), (wide_v, dst_lane));
                            }
                        }
                    }
                    any_changed = true;
                }
            }
            if !removed.iter().any(|&r| r) && insertions.is_empty() {
                continue;
            }
            insertions.sort_by_key(|&(pos, _)| pos);
            let old_body = std::mem::take(&mut self.blocks[b].body);
            let mut new_body = Vec::with_capacity(old_body.len() + insertions.len());
            let mut ins_it = insertions.into_iter().peekable();
            for (pos, id) in old_body.into_iter().enumerate() {
                while let Some(&(ins_pos, ins_id)) = ins_it.peek()
                    && ins_pos == pos
                {
                    new_body.push(ins_id);
                    ins_it.next();
                }
                if !removed[pos] {
                    new_body.push(id);
                }
            }
            for (_, ins_id) in ins_it {
                new_body.push(ins_id);
            }
            self.blocks[b].body = new_body;
        }
        if !repl_extract.is_empty() {
            for inst in &mut self.insts {
                if let Op::Extract(V::Inst(src), k) = inst.op
                    && let Some(&(new_v, new_k)) = repl_extract.get(&(src, k))
                {
                    inst.op = Op::Extract(new_v, new_k);
                }
            }
        }
        any_changed
    }

    fn raw_load_terms_offset(&self, v: V) -> (Vec<V>, u32, bool) {
        // Peel a top-level 2 GiB raw-buffer OOB clamp (`0x7fff_ffc0`) when the
        // inner address splits solely via provably non-wrapping additions/ORs.
        if let Some(op) = self.op_of(v)
            && let Some((inner, 0x7fff_ffc0)) = self.umin_limit(op)
        {
            let mut terms = Vec::new();
            let mut offset = 0u32;
            self.split_byte_address(inner, 6, &mut terms, &mut offset);
            terms.sort_unstable();
            return (terms, offset, true);
        }
        let mut terms = Vec::new();
        let mut offset = 0u32;
        self.split_byte_address(v, 6, &mut terms, &mut offset);
        terms.sort_unstable();
        (terms, offset, false)
    }

    /// Trims unused trailing components from wide
    /// `dx.op.rawBufferLoad.{f32,i32}` calls (`mask` in `{3, 7, 15}`), reducing
    /// VGPR return-tuple pressure and L1 memory bandwidth.
    ///
    /// Unused leading components stay: a load is never moved forward to its
    /// first used component. `LuminanceMinMaxDownsampleInitCS`
    /// (`5e436c09d90ed218`) reads its luminance floor as the third float of a
    /// three-float load at +64 of its constants; read as one float at +72 the
    /// floor came back wrong on RTX 50 cards (drivers 610.x), and the
    /// auto-exposure ran away to white in 21:9 cutscenes, where the black
    /// bars leave the floor as the only lower bound (PR #142 by @nuntax /
    /// VODKA v0.6.3, GPL-3.0-or-later).
    fn narrow_raw_loads(&mut self) {
        let reached = self.reached();
        // Bitmask of extracted lanes 0..=3; `0xFF` means a non-extract or status (lane 4) use.
        let mut used_lanes = vec![0u8; self.insts.len()];
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &p in &blk.phis {
                for_each_operand(&self.insts[p as usize].op, |v| {
                    if let V::Inst(src) = v {
                        used_lanes[src as usize] = 0xFF;
                    }
                });
            }
            for &id in &blk.body {
                if let Op::Extract(V::Inst(src), lane) = self.insts[id as usize].op {
                    if lane <= 3 {
                        if used_lanes[src as usize] != 0xFF {
                            used_lanes[src as usize] |= 1u8 << lane;
                        }
                    } else {
                        used_lanes[src as usize] = 0xFF;
                    }
                    continue;
                }
                for_each_operand(&self.insts[id as usize].op, |v| {
                    if let V::Inst(src) = v {
                        used_lanes[src as usize] = 0xFF;
                    }
                });
            }
            if let Some(Term::CondBr(V::Inst(src), _, _)) = blk.term {
                used_lanes[src as usize] = 0xFF;
            }
        }
        for b in 0..self.blocks.len() {
            if !reached[b] {
                continue;
            }
            for pos in 0..self.blocks[b].body.len() {
                let id = self.blocks[b].body[pos];
                let lanes = used_lanes[id as usize];
                if lanes == 0 || lanes == 0xFF {
                    continue;
                }
                let Some((_, _, orig_w)) = self.raw_read_args(V::Inst(id)) else {
                    continue;
                };
                let max_lane = 31 - u32::from(lanes).leading_zeros();
                if max_lane + 1 < orig_w {
                    let new_mask = self.i8(((1u32 << (max_lane + 1)) - 1) as u8);
                    if let Op::Call(_, ref mut mut_args) = self.insts[id as usize].op {
                        mut_args[4] = new_mask;
                    }
                }
            }
        }
    }

    fn wave_rlf_arg(&self, v: V) -> Option<V> {
        let V::Inst(id) = v else { return None };
        let Op::Call(f, args) = &self.insts[id as usize].op else {
            return None;
        };
        if self
            .funcs
            .get(*f as usize)
            .is_some_and(|func| func.name.starts_with("dx.op.waveReadLaneFirst."))
            && args.len() == 2
            && self.int_k(args[0]) == Some((32, 118))
        {
            Some(args[1])
        } else {
            None
        }
    }

    /// Computes which SSA values are guaranteed wave-uniform across all active lanes.
    ///
    /// Ported from VODKA v0.6.3 (GPL-3.0-or-later).
    fn wave_uniform_set(&self) -> Vec<bool> {
        let mut uni = vec![false; self.insts.len()];
        let tree = (!self.blocks.is_empty()).then(|| self.dominator_tree());
        let mut def_block = vec![usize::MAX; self.insts.len()];
        for (b, blk) in self.blocks.iter().enumerate() {
            for &p in &blk.phis {
                def_block[p as usize] = b;
            }
        }
        let op_uniform = |id: u32, uni: &[bool]| -> bool {
            let is_u = |v: V| match v {
                V::Const(_) | V::Global(_) | V::Func(_) => true,
                V::Inst(i) => uni[i as usize],
            };
            match &self.insts[id as usize].op {
                Op::Bin(_, a, b) | Op::Cmp(_, a, b) => is_u(*a) && is_u(*b),
                Op::Cast(_, v) | Op::Extract(v, _) => is_u(*v),
                Op::Select(c, t, f) => {
                    (is_u(*t) && is_u(*f))
                        && (is_u(*c)
                            || self.wave_rlf_arg(*t) == Some(*f)
                            || self.wave_rlf_arg(*f) == Some(*t))
                }
                Op::Phi(incoming) => {
                    let Some(ref tree) = tree else {
                        return false;
                    };
                    let b = def_block[id as usize];
                    if b == usize::MAX || b == 0 || tree.idom[b] == usize::MAX {
                        return false;
                    }
                    if !incoming.iter().all(|&(v, _)| is_u(v)) {
                        return false;
                    }
                    let n_blocks = self.blocks.len();
                    let mut visited = vec![false; n_blocks];
                    let mut can_escape = vec![false; n_blocks];
                    let mut region = Vec::new();
                    let mut stack = Vec::new();
                    for &(_, pred) in incoming {
                        if pred >= n_blocks || tree.idom[pred] == usize::MAX {
                            return false;
                        }
                        let stop = if dominates(&tree.idom, b, pred) {
                            b
                        } else {
                            tree.idom[b]
                        };
                        for &u in &region {
                            visited[u] = false;
                            can_escape[u] = false;
                        }
                        region.clear();
                        stack.clear();
                        stack.push(pred);
                        visited[pred] = true;
                        region.push(pred);
                        while let Some(x) = stack.pop() {
                            if x == stop {
                                continue;
                            }
                            if x == 0 {
                                return false;
                            }
                            for &p in &tree.preds[x] {
                                if !visited[p] {
                                    visited[p] = true;
                                    region.push(p);
                                    stack.push(p);
                                }
                            }
                        }
                        let mut changed_esc = true;
                        while changed_esc {
                            changed_esc = false;
                            for &u in &region {
                                if u == pred || u == stop || can_escape[u] {
                                    continue;
                                }
                                let escapes = successors(self.blocks[u].term).iter().any(|&s| {
                                    !visited[s]
                                        || (stop == b && s == stop)
                                        || (s != pred && s != stop && can_escape[s])
                                });
                                if escapes {
                                    can_escape[u] = true;
                                    changed_esc = true;
                                }
                            }
                        }
                        for &x in &region {
                            let Some(Term::CondBr(c, t, f)) = self.blocks[x].term else {
                                continue;
                            };
                            if is_u(c) {
                                continue;
                            }
                            if x == pred || x == stop {
                                return false;
                            }
                            if !visited[t]
                                || !visited[f]
                                || (stop == b && (t == stop || f == stop))
                                || can_escape[t]
                                || can_escape[f]
                            {
                                return false;
                            }
                        }
                    }
                    true
                }
                Op::Call(f, args) => {
                    let name = self.funcs[*f as usize].name.as_str();
                    let short = name.strip_prefix("dx.op.").unwrap_or(name);
                    if short.starts_with("groupId.")
                        || (short.starts_with("waveReadLaneFirst.")
                            && args.len() == 2
                            && self.int_k(args[0]) == Some((32, 118)))
                        || short.starts_with("waveActiveAllEqual.")
                        || short.starts_with("waveActiveOp.")
                        || short.starts_with("waveActiveBit.")
                        || short == "waveAnyTrue"
                        || short == "waveAllTrue"
                        || short == "waveActiveBallot"
                    {
                        true
                    } else if short == "createHandleFromBinding" {
                        args.get(3).is_some_and(|&nu| self.int_k(nu) == Some((1, 0)))
                            || args.get(2).is_some_and(|&idx| is_u(idx))
                    } else if short.starts_with("cbufferLoadLegacy.") {
                        args.len() == 3
                            && self.int_k(args[0]) == Some((32, 109))
                            && is_u(args[1])
                            && is_u(args[2])
                    } else if short == "createHandleFromHeap" {
                        args.get(3).is_some_and(|&nu| self.int_k(nu) == Some((1, 0)))
                            || args.get(1).is_some_and(|&idx| is_u(idx))
                    } else if short == "annotateHandle" {
                        args.get(1).is_some_and(|&h| is_u(h))
                    } else if short.starts_with("waveReadLaneAt.") {
                        args.len() == 3
                            && self.int_k(args[0]) == Some((32, 117))
                            && (is_u(args[1]) || is_u(args[2]))
                    } else if short.starts_with("rawBufferLoad.") {
                        self.raw_srv_load(id).is_some()
                            && args.get(1).is_some_and(|&h| is_u(h))
                            && args.get(2).is_some_and(|&idx| is_u(idx))
                            && args
                                .get(3)
                                .is_none_or(|&off| self.undef_value(off) || is_u(off))
                    } else if short.starts_with("unary.")
                        || short.starts_with("unaryBits.")
                        || short.starts_with("binary.")
                        || short.starts_with("tertiary.")
                        || short.starts_with("isSpecialFloat.")
                        || short.starts_with("dot")
                    {
                        args.iter().skip(1).all(|&a| is_u(a))
                    } else {
                        false
                    }
                }
                _ => false,
            }
        };
        for id in 0..self.insts.len() as u32 {
            if matches!(
                self.insts[id as usize].op,
                Op::Bin(..)
                    | Op::Cmp(..)
                    | Op::Cast(..)
                    | Op::Extract(..)
                    | Op::Select(..)
                    | Op::Phi(..)
                    | Op::Call(..)
            ) {
                uni[id as usize] = true;
            }
        }
        loop {
            let mut changed = false;
            for id in 0..self.insts.len() as u32 {
                if uni[id as usize] && !op_uniform(id, &uni) {
                    uni[id as usize] = false;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        uni
    }

    /// [`FOLD`]: eliminates `dx.op.waveReadLaneFirst.*(v)` and
    /// `dx.op.waveReadLaneAt.*(v, _)` when `v` is provably wave-uniform, and
    /// clears `nonUniformIndex` on `dx.op.createHandleFromHeap` when its index
    /// is provably wave-uniform (keeping `nonUniformIndex` on `getDimensions`
    /// handles to prevent AMD `amdxc64.dll+0x861b9f` crashes).
    fn fold_uniform_wave_reads(&mut self) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let reached = self.reached();
        let uni = self.wave_uniform_set();
        // Keep `nonUniformIndex = true` on handles that feed `dx.op.getDimensions`
        // (directly or via `annotateHandle`) to prevent AMD `amdxc64.dll+0x861b9f` crashes.
        let mut keep_nu = vec![false; self.insts.len()];
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &id in &blk.body {
                let Some(inst) = self.insts.get(id as usize) else {
                    continue;
                };
                if let Op::Call(f, args) = &inst.op
                    && self
                        .funcs
                        .get(*f as usize)
                        .is_some_and(|func| func.name == "dx.op.getDimensions")
                    && let Some(&V::Inst(mut h)) = args.get(1)
                {
                    if let Some(slot) = keep_nu.get_mut(h as usize) {
                        *slot = true;
                    }
                    if let Some(h_inst) = self.insts.get(h as usize)
                        && let Op::Call(af, aargs) = &h_inst.op
                        && self
                            .funcs
                            .get(*af as usize)
                            .is_some_and(|func| func.name == "dx.op.annotateHandle")
                        && let Some(&V::Inst(inner)) = aargs.get(1)
                    {
                        h = inner;
                        if let Some(slot) = keep_nu.get_mut(h as usize) {
                            *slot = true;
                        }
                    }
                }
            }
        }
        let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
        let mut clear_nu: Vec<usize> = Vec::new();
        let mut any_repl = false;
        let is_u = |v: V| match v {
            V::Const(_) | V::Global(_) | V::Func(_) => true,
            V::Inst(u) => uni[u as usize],
        };
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &id_u32 in &blk.body {
                let id = id_u32 as usize;
                let Op::Call(f, args) = &self.insts[id].op else {
                    continue;
                };
                let name = self.funcs[*f as usize].name.as_str();
                if name.starts_with("dx.op.waveReadLaneFirst.")
                    && args.len() == 2
                    && self.int_k(args[0]) == Some((32, 118))
                    && is_u(args[1])
                {
                    repl[id] = Some(args[1]);
                    any_repl = true;
                } else if name.starts_with("dx.op.waveReadLaneAt.")
                    && args.len() == 3
                    && self.int_k(args[0]) == Some((32, 117))
                    && is_u(args[1])
                {
                    repl[id] = Some(args[1]);
                    any_repl = true;
                } else if name == "dx.op.createHandleFromHeap"
                    && !keep_nu[id]
                    && let Some(&idx) = args.get(1)
                    && let Some(&nu) = args.get(3)
                    && self.int_k(nu) == Some((1, 1))
                    && is_u(idx)
                {
                    clear_nu.push(id);
                }
            }
        }
        if !any_repl && clear_nu.is_empty() {
            return false;
        }
        if !clear_nu.is_empty() {
            let f_false = self.bool(false);
            for id in clear_nu {
                if let Op::Call(_, ref mut args) = self.insts[id].op {
                    args[3] = f_false;
                }
            }
        }
        if any_repl {
            self.rewrite_values(&repl);
        }
        true
    }

    /// Checks that `rlf_v`, after replacing `dx.op.waveReadLaneFirst(118, arg)`
    /// calls inside `hdr` with `arg`, is structurally equal to loop-invariant `inv_v`.
    ///
    /// Ported from `vodka-main` (`crates/larp-shader/src/emit/bitcode/opt.rs`, GPL-3.0-or-later).
    fn strip_rlf_eq(&self, in_hdr: &[bool], rlf_v: V, inv_v: V, depth: u8) -> bool {
        if depth > 16 {
            return false;
        }
        if let Some(arg) = self.wave_rlf_arg(rlf_v) {
            return self.strip_rlf_eq(in_hdr, arg, inv_v, depth + 1);
        }
        if let V::Inst(ri) = rlf_v
            && let Op::Select(_, t, f) = &self.insts[ri as usize].op
            && (self.wave_rlf_arg(*t) == Some(*f) || self.wave_rlf_arg(*f) == Some(*t))
        {
            let inner = if self.wave_rlf_arg(*t) == Some(*f) {
                *f
            } else {
                *t
            };
            return self.strip_rlf_eq(in_hdr, inner, inv_v, depth + 1);
        }
        if let (Some(ka), Some(kb)) = (self.int_k(rlf_v), self.int_k(inv_v)) {
            return ka == kb;
        }
        if let V::Inst(ri) = rlf_v
            && !in_hdr[ri as usize]
        {
            return rlf_v == inv_v;
        }
        let (V::Inst(ri), V::Inst(ii)) = (rlf_v, inv_v) else {
            return rlf_v == inv_v;
        };
        if in_hdr[ii as usize] {
            return false;
        }
        match (&self.insts[ri as usize].op, &self.insts[ii as usize].op) {
            (Op::Cast(ca, xa), Op::Cast(cb, xb)) => {
                ca == cb && self.strip_rlf_eq(in_hdr, *xa, *xb, depth + 1)
            }
            (Op::Extract(xa, ia), Op::Extract(xb, ib)) => {
                ia == ib && self.strip_rlf_eq(in_hdr, *xa, *xb, depth + 1)
            }
            (Op::Bin(oa, la, ra), Op::Bin(ob, lb, rb)) if oa == ob => {
                let direct = self.strip_rlf_eq(in_hdr, *la, *lb, depth + 1)
                    && self.strip_rlf_eq(in_hdr, *ra, *rb, depth + 1);
                if direct {
                    return true;
                }
                matches!(oa, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                    && self.strip_rlf_eq(in_hdr, *la, *rb, depth + 1)
                    && self.strip_rlf_eq(in_hdr, *ra, *lb, depth + 1)
            }
            (Op::Cmp(pa, la, ra), Op::Cmp(pb, lb, rb)) if pa == pb => {
                let direct = self.strip_rlf_eq(in_hdr, *la, *lb, depth + 1)
                    && self.strip_rlf_eq(in_hdr, *ra, *rb, depth + 1);
                if direct {
                    return true;
                }
                matches!(
                    *pa,
                    pred::EQ | pred::NE | pred::OEQ | pred::ONE | pred::UEQ | pred::UNE
                ) && self.strip_rlf_eq(in_hdr, *la, *rb, depth + 1)
                    && self.strip_rlf_eq(in_hdr, *ra, *lb, depth + 1)
            }
            (Op::Select(ca, ta, fa), Op::Select(cb, tb, fb)) => {
                self.strip_rlf_eq(in_hdr, *ca, *cb, depth + 1)
                    && self.strip_rlf_eq(in_hdr, *ta, *tb, depth + 1)
                    && self.strip_rlf_eq(in_hdr, *fa, *fb, depth + 1)
            }
            _ => false,
        }
    }

    fn flatten_bool_and(&self, v: V, out: &mut Vec<V>, depth: u8) {
        if depth < 16
            && let V::Inst(id) = v
            && let Op::Bin(Bin::And, a, b) = self.insts[id as usize].op
        {
            self.flatten_bool_and(a, out, depth + 1);
            self.flatten_bool_and(b, out, depth + 1);
            return;
        }
        out.push(v);
    }

    fn collect_negated_conjuncts(&self, v: V, out: &mut Vec<V>, depth: u8) -> bool {
        if depth > 16 {
            return false;
        }
        let V::Inst(id) = v else { return false };
        match self.insts[id as usize].op {
            Op::Bin(Bin::Xor, a, b) => {
                if self.int_k(b) == Some((1, 1)) {
                    self.flatten_bool_and(a, out, 0);
                    true
                } else if self.int_k(a) == Some((1, 1)) {
                    self.flatten_bool_and(b, out, 0);
                    true
                } else {
                    false
                }
            }
            Op::Select(cond, t, f) if self.int_k(f) == Some((1, 1)) => {
                self.flatten_bool_and(cond, out, 0);
                self.collect_negated_conjuncts(t, out, depth + 1)
            }
            Op::Select(cond, t, f) if self.int_k(t) == Some((1, 1)) => {
                let V::Inst(cid) = cond else { return false };
                let Op::Bin(Bin::Xor, a, b) = self.insts[cid as usize].op else {
                    return false;
                };
                if self.int_k(b) == Some((1, 1)) {
                    self.flatten_bool_and(a, out, 0);
                } else if self.int_k(a) == Some((1, 1)) {
                    self.flatten_bool_and(b, out, 0);
                } else {
                    return false;
                }
                self.collect_negated_conjuncts(f, out, depth + 1)
            }
            Op::Bin(Bin::Or, a, b) => {
                self.collect_negated_conjuncts(a, out, depth + 1)
                    && self.collect_negated_conjuncts(b, out, depth + 1)
            }
            _ => false,
        }
    }

    /// [`FOLD`]: collapses single-block `dx.op.waveReadLaneFirst` waterfall
    /// self-loops whose match payload is loop-invariant (pure ALU / reads) and
    /// whose match condition compares `waveReadLaneFirst`-scalarized tuple words
    /// against the lane's own pre-loop tuple over `>= 64` iterations.
    ///
    /// Ported from `vodka-main` (`crates/larp-shader/src/emit/bitcode/opt.rs`, GPL-3.0-or-later).
    fn collapse_invariant_wave_waterfalls(&mut self) -> bool {
        let n_blocks = self.blocks.len();
        if n_blocks < 3 {
            return false;
        }
        let effects = self.effects();
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n_blocks];
        for (b, blk) in self.blocks.iter().enumerate() {
            for &s in successors(blk.term).iter() {
                preds[s].push(b);
            }
        }
        let mut uses = vec![0u32; self.insts.len()];
        for blk in &self.blocks {
            for &id in blk.phis.iter().chain(&blk.body) {
                for_each_operand(&self.insts[id as usize].op, |v| {
                    if let V::Inst(u) = v {
                        uses[u as usize] += 1;
                    }
                });
            }
            if let Some(Term::CondBr(V::Inst(c), _, _)) = blk.term {
                uses[c as usize] += 1;
            }
        }

        let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
        let mut any = false;

        for hdr in 1..n_blocks {
            if preds[hdr].len() != 2 {
                continue;
            }
            let pre = if preds[hdr][0] == hdr && preds[hdr][1] != hdr {
                preds[hdr][1]
            } else if preds[hdr][1] == hdr && preds[hdr][0] != hdr {
                preds[hdr][0]
            } else {
                continue;
            };
            if !matches!(self.blocks[pre].term, Some(Term::Br(t)) if t == hdr) {
                continue;
            }
            let Some(Term::CondBr(cond_v, t_blk, f_blk)) = self.blocks[hdr].term else {
                continue;
            };
            let (cont_on_true, exit_b) = if t_blk == hdr && f_blk != hdr {
                (true, f_blk)
            } else if f_blk == hdr && t_blk != hdr {
                (false, t_blk)
            } else {
                continue;
            };
            if self.blocks[hdr].phis.is_empty() {
                continue;
            }

            // Ensure no writes or unsupported wave/quad ops inside `hdr`.
            let effects_ok = self.blocks[hdr].body.iter().all(|&id| {
                match self.class(&effects, id) {
                    Effect::Pure | Effect::Reads => true,
                    Effect::Lanes => self.wave_rlf_arg(V::Inst(id)).is_some(),
                    Effect::Writes => false,
                }
            });
            if !effects_ok {
                continue;
            }

            let mut in_hdr = vec![false; self.insts.len()];
            for &id in self.blocks[hdr].phis.iter().chain(&self.blocks[hdr].body) {
                in_hdr[id as usize] = true;
            }

            let two_arm = |phi_id: u32| -> Option<(V, V)> {
                let Op::Phi(inc) = &self.insts[phi_id as usize].op else {
                    return None;
                };
                if inc.len() != 2 {
                    return None;
                }
                if inc[0].1 == pre && inc[1].1 == hdr {
                    Some((inc[0].0, inc[1].0))
                } else if inc[1].1 == pre && inc[0].1 == hdr {
                    Some((inc[1].0, inc[0].0))
                } else {
                    None
                }
            };

            let mut counter: Option<(u32, u32, u32)> = None;
            let mut acc_phis: Vec<(u32, u32)> = Vec::new();
            let mut match_cond: Option<V> = None;
            let mut phis_ok = true;
            for &phi_id in &self.blocks[hdr].phis {
                let Some((pre_v, back_v)) = two_arm(phi_id) else {
                    phis_ok = false;
                    break;
                };
                if let Some((w, 0)) = self.int_k(pre_v)
                    && let V::Inst(next_id) = back_v
                    && in_hdr[next_id as usize]
                    && let Op::Bin(Bin::Add, a, b) = self.insts[next_id as usize].op
                    && ((a == V::Inst(phi_id) && self.int_k(b) == Some((w, 1)))
                        || (b == V::Inst(phi_id) && self.int_k(a) == Some((w, 1))))
                {
                    if counter.is_some() {
                        phis_ok = false;
                        break;
                    }
                    counter = Some((phi_id, w, next_id));
                    continue;
                }
                let V::Inst(upd_id) = back_v else {
                    phis_ok = false;
                    break;
                };
                let Op::Select(sel_c, _, sel_f) = self.insts[upd_id as usize].op else {
                    phis_ok = false;
                    break;
                };
                if !in_hdr[upd_id as usize] || sel_f != V::Inst(phi_id) {
                    phis_ok = false;
                    break;
                }
                match match_cond {
                    None => match_cond = Some(sel_c),
                    Some(prev_c) if prev_c == sel_c => {}
                    Some(_) => {
                        phis_ok = false;
                        break;
                    }
                }
                acc_phis.push((phi_id, upd_id));
            }
            if !phis_ok {
                continue;
            }
            let Some((i_phi, cnt_w, i_next)) = counter else {
                continue;
            };
            if acc_phis.is_empty() != match_cond.is_none() {
                continue;
            }

            let V::Inst(cond_id) = cond_v else {
                continue;
            };
            let is_bound = |v: V| -> bool {
                let V::Inst(id) = v else { return false };
                let Op::Cmp(p, x, y) = self.insts[id as usize].op else {
                    return false;
                };
                let next_v = V::Inst(i_next);
                if cont_on_true {
                    match (p, x == next_v, y == next_v) {
                        (pred::IULT, true, false) => {
                            self.int_k(y).is_some_and(|(w, k)| w == cnt_w && k >= 64)
                        }
                        (pred::IULE, true, false) => {
                            self.int_k(y).is_some_and(|(w, k)| w == cnt_w && k >= 63)
                        }
                        (pred::IUGT, false, true) => {
                            self.int_k(x).is_some_and(|(w, k)| w == cnt_w && k >= 64)
                        }
                        (pred::IUGE, false, true) => {
                            self.int_k(x).is_some_and(|(w, k)| w == cnt_w && k >= 63)
                        }
                        _ => false,
                    }
                } else {
                    match (p, x == next_v, y == next_v) {
                        (pred::IUGE, true, false) => {
                            self.int_k(y).is_some_and(|(w, k)| w == cnt_w && k >= 64)
                        }
                        (pred::IUGT, true, false) => {
                            self.int_k(y).is_some_and(|(w, k)| w == cnt_w && k >= 63)
                        }
                        (pred::IULE, false, true) => {
                            self.int_k(x).is_some_and(|(w, k)| w == cnt_w && k >= 64)
                        }
                        (pred::IULT, false, true) => {
                            self.int_k(x).is_some_and(|(w, k)| w == cnt_w && k >= 63)
                        }
                        _ => false,
                    }
                }
            };
            let mut conjs = Vec::new();
            let mut branch_ok = false;
            match self.insts[cond_id as usize].op {
                Op::Bin(Bin::And, ca, cb) if cont_on_true => {
                    let no_match = if is_bound(cb) {
                        Some(ca)
                    } else if is_bound(ca) {
                        Some(cb)
                    } else {
                        None
                    };
                    if let (Some(no_match), Some(mc)) = (no_match, match_cond) {
                        self.flatten_bool_and(mc, &mut conjs, 0);
                        let mut neg_conjs = Vec::new();
                        if self.collect_negated_conjuncts(no_match, &mut neg_conjs, 0)
                            && conjs.len() == neg_conjs.len()
                            && conjs.iter().all(|c| neg_conjs.contains(c))
                            && neg_conjs.iter().all(|c| conjs.contains(c))
                        {
                            branch_ok = true;
                        }
                    }
                }
                Op::Bin(Bin::Or, ca, cb) if !cont_on_true => {
                    let pos_match = if is_bound(cb) {
                        Some(ca)
                    } else if is_bound(ca) {
                        Some(cb)
                    } else {
                        None
                    };
                    if let Some(pm) = pos_match {
                        self.flatten_bool_and(pm, &mut conjs, 0);
                        if let Some(mc) = match_cond {
                            let mut mc_conjs = Vec::new();
                            self.flatten_bool_and(mc, &mut mc_conjs, 0);
                            branch_ok = conjs.len() == mc_conjs.len()
                                && conjs.iter().all(|c| mc_conjs.contains(c))
                                && mc_conjs.iter().all(|c| conjs.contains(c));
                        } else {
                            branch_ok = !conjs.is_empty();
                        }
                    }
                }
                _ => {}
            }
            if !branch_ok {
                continue;
            }

            let conjuncts_ok = conjs.iter().all(|&c| {
                let V::Inst(cid) = c else { return false };
                let Op::Cmp(pred::EQ, lhs, rhs) = self.insts[cid as usize].op else {
                    return false;
                };
                let inv_lhs = !matches!(lhs, V::Inst(i) if in_hdr[i as usize]);
                let inv_rhs = !matches!(rhs, V::Inst(i) if in_hdr[i as usize]);
                (inv_rhs && self.strip_rlf_eq(&in_hdr, lhs, rhs, 0))
                    || (inv_lhs && self.strip_rlf_eq(&in_hdr, rhs, lhs, 0))
            });
            if !conjuncts_ok {
                continue;
            }

            if uses[i_phi as usize] != 1
                || acc_phis.iter().any(|&(acc, _)| uses[acc as usize] != 1)
            {
                continue;
            }

            let mut is_upd = vec![false; self.insts.len()];
            let mut roots = Vec::new();
            for &(_, upd_id) in &acc_phis {
                is_upd[upd_id as usize] = true;
                let Op::Select(_, val_m, _) = self.insts[upd_id as usize].op else {
                    unreachable!();
                };
                roots.push(val_m);
            }
            let mut ext_uses = vec![0u32; self.insts.len()];
            for &id in self.blocks[hdr].phis.iter().chain(&self.blocks[hdr].body) {
                ext_uses[id as usize] = uses[id as usize];
            }
            for &id in self.blocks[hdr].phis.iter().chain(&self.blocks[hdr].body) {
                for_each_operand(&self.insts[id as usize].op, |v| {
                    if let V::Inst(u) = v
                        && in_hdr[u as usize]
                    {
                        ext_uses[u as usize] -= 1;
                    }
                });
            }
            if let Term::CondBr(V::Inst(c), _, _) = self.blocks[hdr].term.unwrap()
                && in_hdr[c as usize]
            {
                ext_uses[c as usize] -= 1;
            }
            if ext_uses[i_phi as usize] != 0
                || ext_uses[i_next as usize] != 0
                || acc_phis
                    .iter()
                    .any(|&(acc, _)| ext_uses[acc as usize] != 0)
            {
                continue;
            }
            for &id in &self.blocks[hdr].body {
                if !is_upd[id as usize] && ext_uses[id as usize] > 0 {
                    roots.push(V::Inst(id));
                }
            }

            let mut hoist_mark = vec![false; self.insts.len()];
            let mut stack = roots;
            let mut payload_ok = true;
            while let Some(v) = stack.pop() {
                let V::Inst(id) = v else { continue };
                if !in_hdr[id as usize] || hoist_mark[id as usize] {
                    continue;
                }
                if matches!(self.insts[id as usize].op, Op::Phi(..))
                    || is_upd[id as usize]
                    || matches!(self.class(&effects, id), Effect::Lanes | Effect::Writes)
                {
                    payload_ok = false;
                    break;
                }
                hoist_mark[id as usize] = true;
                for_each_operand(&self.insts[id as usize].op, |op| stack.push(op));
            }
            if !payload_ok {
                continue;
            }

            let hoisted: Vec<u32> = self.blocks[hdr]
                .body
                .iter()
                .copied()
                .filter(|&id| hoist_mark[id as usize])
                .collect();
            self.blocks[pre].body.extend(hoisted);
            for &(_, upd_id) in &acc_phis {
                let Op::Select(_, val_m, _) = self.insts[upd_id as usize].op else {
                    unreachable!();
                };
                repl[upd_id as usize] = Some(val_m);
            }

            self.blocks[pre].term = Some(Term::Br(exit_b));
            for &phi_id in &self.blocks[exit_b].phis {
                if let Op::Phi(inc) = &mut self.insts[phi_id as usize].op {
                    for (_, b) in inc.iter_mut() {
                        if *b == hdr {
                            *b = pre;
                        }
                    }
                }
            }
            self.blocks[hdr].phis.clear();
            self.blocks[hdr].body.clear();
            self.blocks[hdr].term = Some(Term::Ret);
            preds[hdr].clear();
            preds[exit_b].retain(|&p| p != hdr);
            preds[exit_b].push(pre);
            any = true;
        }

        if !any {
            return false;
        }
        for inst in &mut self.insts {
            map_operands(&mut inst.op, |v| resolve(&repl, v));
        }
        for blk in &mut self.blocks {
            if let Some(Term::CondBr(c, t, f)) = blk.term {
                blk.term = Some(Term::CondBr(resolve(&repl, c), t, f));
            }
        }
        true
    }

    /// Contracts single-use, same-block `fmul` + `fadd` (and `fmul` + `fsub` with
    /// a finite constant) into `dx.op.tertiary.f32(FMad)` ONLY for instructions
    /// outside [`Module::strict_fp_insts`], preserving 100% bit-exact `SV_Position`
    /// and `SV_Depth` invariance.
    ///
    /// Ported from `vodka-main` (`crates/larp-shader/src/emit/bitcode/opt.rs`, GPL-3.0-or-later).
    fn contract_non_strict_fmad(&mut self) -> bool {
        let strict_fp = self.strict_fp_insts();
        let reached = self.reached();
        let mut uses = vec![0u32; self.insts.len()];
        let mut def_block = vec![usize::MAX; self.insts.len()];
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &p in &blk.phis {
                def_block[p as usize] = b;
            }
            for &id in &blk.body {
                def_block[id as usize] = b;
            }
            for &id in blk.phis.iter().chain(&blk.body) {
                for_each_operand(&self.insts[id as usize].op, |v| {
                    if let V::Inst(u) = v {
                        uses[u as usize] += 1;
                    }
                });
            }
            if let Some(Term::CondBr(V::Inst(u), _, _)) = blk.term {
                uses[u as usize] += 1;
            }
        }
        let mut fmad_decl: Option<(u32, V)> = None;
        let mut changed = false;
        let num_blocks = self.blocks.len();
        for b in 0..num_blocks {
            if !reached[b] {
                continue;
            }
            for pos in 0..self.blocks[b].body.len() {
                let i = self.blocks[b].body[pos];
                if strict_fp[i as usize]
                    || !matches!(self.types[self.insts[i as usize].ty.0 as usize], TypeDef::Float)
                {
                    continue;
                }
                let single_mul = |v: V| -> Option<(V, V)> {
                    let V::Inst(mi) = v else { return None };
                    if uses[mi as usize] != 1
                        || def_block[mi as usize] != b
                        || strict_fp[mi as usize]
                    {
                        return None;
                    }
                    match self.insts[mi as usize].op {
                        Op::Bin(Bin::Mul, x, y) => Some((x, y)),
                        _ => None,
                    }
                };
                let fmad_operands = match self.insts[i as usize].op {
                    Op::Bin(Bin::Add, a, b_op) => {
                        if let Some((x, y)) = single_mul(a) {
                            Some((x, y, b_op))
                        } else if let Some((x, y)) = single_mul(b_op) {
                            Some((x, y, a))
                        } else {
                            None
                        }
                    }
                    Op::Bin(Bin::Sub, a, b_op) => {
                        if let Some((x, y)) = single_mul(a)
                            && let Some(kb) = self.f32_value(b_op).filter(|v| v.is_finite())
                        {
                            Some((x, y, self.f32((-kb).to_bits())))
                        } else if let Some((x, y)) = single_mul(b_op) {
                            if let Some(kx) = self.f32_value(x).filter(|v| v.is_finite()) {
                                Some((self.f32((-kx).to_bits()), y, a))
                            } else {
                                self.f32_value(y)
                                    .filter(|v| v.is_finite())
                                    .map(|ky| (x, self.f32((-ky).to_bits()), a))
                            }
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                if let Some((x, y, z)) = fmad_operands {
                    let (fmad_fn, k46) = *fmad_decl.get_or_insert_with(|| {
                        let f32t = self.float();
                        let i32t = self.int(32);
                        let sig = self.func_ty(f32t, vec![i32t, f32t, f32t, f32t]);
                        let V::Func(f) =
                            self.function("dx.op.tertiary.f32", sig, Some(Attr::ReadNone), false)
                        else {
                            unreachable!()
                        };
                        (f, self.i32(46))
                    });
                    self.insts[i as usize].op = Op::Call(fmad_fn, vec![k46, x, y, z]);
                    changed = true;
                }
            }
        }
        changed
    }

    /// [`REUSE`]: hoists duplicate pure `createHandleFromHeap` / `annotateHandle`
    /// chains across sibling branches to their lowest common dominator when all
    /// operands already dominate that block, then lets `merge()` deduplicate them.
    ///
    /// Ported from VODKA v0.6.3 (GPL-3.0-or-later) with trap and `#1723`
    /// `heap_index_kinds` guards.
    fn hoist_heap_handles(&mut self) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let effects = self.effects();
        let is_pure_handle_op = |id: u32| -> bool {
            if self.class(&effects, id) != Effect::Pure {
                return false;
            }
            match &self.insts[id as usize].op {
                Op::Bin(op, ..) => !matches!(op, Bin::UDiv | Bin::SDiv | Bin::URem),
                Op::Cmp(..) | Op::Select(..) | Op::Cast(..) => true,
                Op::Call(f, args) => {
                    let f = &self.funcs[*f as usize];
                    f.attr == Some(Attr::ReadNone)
                        && (f.name != "dx.op.createHandleFromHeap"
                            || args.get(3).is_some_and(|&nu| self.int_k(nu) == Some((1, 0))))
                }
                _ => false,
            }
        };

        let mut needed = vec![false; self.insts.len()];
        let mut work = Vec::new();
        for blk in &self.blocks {
            for &id in &blk.body {
                if let Op::Call(f, args) = &self.insts[id as usize].op
                    && self.funcs[*f as usize].name == "dx.op.createHandleFromHeap"
                    && args.get(3).is_some_and(|&nu| self.int_k(nu) == Some((1, 0)))
                    && !needed[id as usize]
                {
                    needed[id as usize] = true;
                    work.push(id);
                }
            }
        }
        if work.is_empty() {
            return false;
        }
        while let Some(id) = work.pop() {
            for_each_operand(&self.insts[id as usize].op, |v| {
                if let V::Inst(u) = v
                    && !needed[u as usize]
                    && is_pure_handle_op(u)
                {
                    needed[u as usize] = true;
                    work.push(u);
                }
            });
        }
        for blk in &self.blocks {
            for &id in &blk.body {
                if let Op::Call(f, args) = &self.insts[id as usize].op
                    && self.funcs[*f as usize].name == "dx.op.annotateHandle"
                    && let Some(&V::Inst(h)) = args.get(1)
                    && needed[h as usize]
                {
                    needed[id as usize] = true;
                }
            }
        }

        let mut any_changed = false;
        for _ in 0..8 {
            let tree = self.dominator_tree();
            if tree.order.len() < 3 {
                break;
            }
            let index_kinds = self.heap_index_kinds();
            let n = self.blocks.len();
            let mut depth = vec![0usize; n];
            for &b in tree.order.iter().skip(1) {
                depth[b] = depth[tree.idom[b]] + 1;
            }
            let lca_of = |mut a: usize, mut b: usize| -> usize {
                while depth[a] > depth[b] {
                    a = tree.idom[a];
                }
                while depth[b] > depth[a] {
                    b = tree.idom[b];
                }
                while a != b {
                    a = tree.idom[a];
                    b = tree.idom[b];
                }
                a
            };

            let mut def_block = vec![usize::MAX; self.insts.len()];
            for &b in &tree.order {
                for &id in self.blocks[b].phis.iter().chain(&self.blocks[b].body) {
                    def_block[id as usize] = b;
                }
            }

            let mut index_by_key: FxHashMap<Key, usize> = FxHashMap::default();
            let mut groups: Vec<Vec<(usize, u32)>> = Vec::new();
            for &b in &tree.order {
                if b == 0 {
                    continue;
                }
                for &id in &self.blocks[b].body {
                    if !needed[id as usize] {
                        continue;
                    }
                    let Some(key) = self.key(id) else {
                        continue;
                    };
                    if let Some(&gi) = index_by_key.get(&key) {
                        groups[gi].push((b, id));
                    } else {
                        index_by_key.insert(key, groups.len());
                        groups.push(vec![(b, id)]);
                    }
                }
            }

            let mut move_out = vec![false; self.insts.len()];
            let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
            let mut hoist_to: Vec<Vec<u32>> = vec![Vec::new(); n];
            let mut round_changed = false;

            for occs in groups {
                if occs.len() < 2 {
                    continue;
                }
                // Preserve #1723: never merge duplicate index ops if one feeds a
                // uniform heap handle and another feeds a non-uniform handle.
                let combined_kind = occs
                    .iter()
                    .fold(0u8, |acc, &(_, id)| acc | index_kinds[id as usize]);
                if combined_kind == 3 {
                    continue;
                }
                let first_b = occs[0].0;
                if occs.iter().all(|&(b, _)| b == first_b) {
                    continue;
                }
                let lca = occs
                    .iter()
                    .skip(1)
                    .fold(first_b, |acc, &(b, _)| lca_of(acc, b));
                if occs.iter().any(|&(b, _)| b == lca) {
                    continue;
                }
                let rep = occs[0].1;
                let mut ready = true;
                for_each_operand(&self.insts[rep as usize].op, |v| {
                    if let V::Inst(op) = v {
                        let db = def_block[op as usize];
                        if db == usize::MAX || !dominates(&tree.idom, db, lca) {
                            ready = false;
                        }
                    }
                });
                if !ready {
                    continue;
                }
                move_out[rep as usize] = true;
                hoist_to[lca].push(rep);
                for &(_, other) in &occs[1..] {
                    repl[other as usize] = Some(V::Inst(rep));
                }
                round_changed = true;
            }

            if !round_changed {
                break;
            }
            any_changed = true;
            for &b in &tree.order {
                self.blocks[b]
                    .body
                    .retain(|&id| !move_out[id as usize] && repl[id as usize].is_none());
                if !hoist_to[b].is_empty() {
                    self.blocks[b].body.extend(hoist_to[b].iter().copied());
                }
            }
            self.rewrite_values(&repl);
        }
        any_changed
    }

    /// [`DEAD`]: keeps the instructions with an effect, the branch
    /// conditions, and what they read, transitively; the rest leave their
    /// blocks. Blocks no branch reaches are emptied (they are not written).
    fn drop_dead(&mut self) {
        self.drop_dead_insts();
        self.drop_unused_functions();
        self.drop_unused_globals();
    }

    /// See [`Usage`]: over the blocks reached from the entry.
    pub(crate) fn usage(&self) -> Usage {
        let mut u = Usage::default();
        let reached = self.reached();
        let wide = |ty: Ty| self.types[ty.0 as usize] == TypeDef::Int(64);
        // The first field of a handle's annotation: its kind, with the UAV
        // bit; the second: the component type and count.
        let annotation = |h: V| -> Option<(i64, i64)> {
            let V::Inst(a) = h else { return None };
            let Op::Call(f, args) = &self.insts[a as usize].op else {
                return None;
            };
            if self.funcs[*f as usize].name != "dx.op.annotateHandle" {
                return None;
            }
            let V::Const(props) = *args.get(2)? else {
                return None;
            };
            let Const::Aggregate(fields) = &self.consts[props as usize].1 else {
                return None;
            };
            match (
                &self.consts[fields[0] as usize].1,
                &self.consts[fields[1] as usize].1,
            ) {
                (Const::Int(kind), Const::Int(components)) => Some((*kind, *components)),
                _ => None,
            }
        };
        for (_, blk) in self.blocks.iter().enumerate().filter(|(b, _)| reached[*b]) {
            for &i in blk.phis.iter().chain(&blk.body) {
                let inst = &self.insts[i as usize];
                u.int64 |= wide(inst.ty);
                for_each_operand(&inst.op, |v| u.int64 |= wide(self.type_of(v)));
                let Op::Call(f, args) = &inst.op else {
                    continue;
                };
                let name = self.funcs[*f as usize].name.as_str();
                let name = name.strip_prefix("dx.op.").unwrap_or(name);
                if name.starts_with("wave") || name.starts_with("quad") {
                    u.wave_ops = true;
                } else if name == "createHandleFromHeap" {
                    match args.get(2).and_then(|&s| self.int_k(s)) {
                        Some((_, 0)) => u.heap_views = true,
                        _ => u.heap_samplers = true,
                    }
                } else if name == "annotateHandle" {
                    u.rovs |= annotation(V::Inst(i)).is_some_and(|(kind, _)| kind & 0x2000 != 0);
                } else if name.starts_with("atomic") && name.ends_with(".i64") {
                    u.atomic64 = true;
                } else if name.starts_with("textureLoad") || name.starts_with("bufferLoad") {
                    u.typed_uav_loads |= args.get(1).and_then(|&h| annotation(h)).is_none_or(
                        |(kind, components)| kind & 0x1000 != 0 && components >> 8 & 0xff > 1,
                    );
                }
            }
        }
        u
    }

    /// The DXIL validator rejects globals whose last use was removed, including
    /// group-shared exchange slots in unreachable blocks.
    fn drop_unused_globals(&mut self) {
        if self.globals.is_empty() {
            return;
        }
        let mut used = vec![false; self.globals.len()];
        for blk in &self.blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                for_each_operand(&self.insts[i as usize].op, |v| {
                    if let V::Global(g) = v {
                        used[g as usize] = true;
                    }
                });
            }
        }
        for md in &self.mds {
            if let MdDef::Value(_, V::Global(g)) = md {
                used[*g as usize] = true;
            }
        }
        if used.iter().all(|&u| u) {
            return;
        }
        let mut new = vec![u32::MAX; used.len()];
        for (next, (old, _)) in used.iter().enumerate().filter(|u| *u.1).enumerate() {
            new[old] = next as u32;
        }
        let mut old = 0;
        self.globals.retain(|_| {
            old += 1;
            used[old - 1]
        });
        let renumber = |v: V| match v {
            V::Global(g) if used[g as usize] => V::Global(new[g as usize]),
            v => v,
        };
        for inst in &mut self.insts {
            map_operands(&mut inst.op, renumber);
        }
        for md in &mut self.mds {
            if let MdDef::Value(_, v) = md {
                *v = renumber(*v);
            }
        }
    }

    /// Declarations no remaining call names leave the module (the validator
    /// refuses an external function nothing uses); the others keep their
    /// order, so `main` stays function 0.
    fn drop_unused_functions(&mut self) {
        let mut used: Vec<bool> = self.funcs.iter().map(|f| f.body).collect();
        for blk in &self.blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                if let Op::Call(f, _) = self.insts[i as usize].op {
                    used[f as usize] = true;
                }
            }
        }
        for md in &self.mds {
            if let MdDef::Value(_, V::Func(f)) = md {
                used[*f as usize] = true;
            }
        }
        if used.iter().all(|&u| u) {
            return;
        }
        let mut new = vec![u32::MAX; used.len()];
        for (next, (old, _)) in used.iter().enumerate().filter(|u| *u.1).enumerate() {
            new[old] = next as u32;
        }
        let mut old = 0;
        self.funcs.retain(|_| {
            old += 1;
            used[old - 1]
        });
        self.func_ids = self
            .funcs
            .iter()
            .enumerate()
            .map(|(i, f)| (f.name.clone(), i as u32))
            .collect();
        // Instructions that left their block keep a stale number: nothing
        // reads them again.
        for inst in &mut self.insts {
            if let Op::Call(f, _) = &mut inst.op
                && used[*f as usize]
            {
                *f = new[*f as usize];
            }
        }
        for md in &mut self.mds {
            if let MdDef::Value(_, V::Func(f)) = md {
                *f = new[*f as usize];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `main` with one block and a function of each kind of effect.
    struct Kit {
        m: Module,
        b: usize,
        pure: V,
        reads: V,
        writes: V,
    }

    fn kit() -> Kit {
        let mut m = Module::default();
        let i32t = m.int(32);
        let void = m.void();
        let fty = m.func_ty(i32t, vec![i32t, i32t]);
        m.ptr(fty);
        let pure = m.function("dx.op.binary.i32", fty, Some(Attr::ReadNone), false);
        let reads = m.function("dx.op.bufferLoad.i32", fty, Some(Attr::ReadOnly), false);
        let writes = m.function("dx.op.bufferStore.i32", fty, Some(Attr::NoUnwind), false);
        let main_ty = m.func_ty(void, vec![]);
        m.ptr(main_ty);
        m.function("main", main_ty, None, true);
        let b = m.new_block();
        Kit {
            m,
            b,
            pure,
            reads,
            writes,
        }
    }

    fn body(m: &Module, b: usize) -> usize {
        m.blocks[b].body.len()
    }

    #[test]
    fn only_reachable_exchange_arrays_survive_and_their_uses_are_remapped() {
        let Kit { mut m, b, .. } = kit();
        let word = m.int(32);
        let pair = m.array(2, word);
        let dead = m.global("dead", pair, 3);
        let live = m.global("live", pair, 3);
        let zero = m.i32(0);
        let unreachable = m.new_block();
        for (block, array) in [(b, live), (unreachable, dead)] {
            let ptr = m.element(block, array, zero);
            m.store(block, ptr, zero);
            m.terminate(block, Term::Ret);
        }
        m.optimise(DEAD);
        assert_eq!(m.globals.len(), 1);
        assert_eq!(m.globals[0].name, "live");
        let ptr = m.blocks[b].body[0];
        assert!(matches!(m.insts[ptr as usize].op, Op::Gep(_, V::Global(0), _)));
        m.write();
    }

    #[test]
    fn unread_results_without_effect_are_dropped() {
        let Kit {
            mut m,
            b,
            pure,
            reads,
            writes,
        } = kit();
        let (one, two) = (m.i32(1), m.i32(2));
        let used = m.call(b, reads, vec![one, two]);
        let dead = m.call(b, reads, vec![two, one]);
        let chain = m.bin(b, Bin::Add, dead, one);
        let _unread = m.call(b, pure, vec![chain, two]);
        // A store's result is unread and stays, with what it reads.
        let kept = m.bin(b, Bin::Add, used, two);
        m.call(b, writes, vec![kept, one]);
        m.terminate(b, Term::Ret);
        m.optimise(DEAD);
        assert_eq!(body(&m, b), 3, "the load, the add and the store");
        m.write();
    }

    #[test]
    fn branch_conditions_and_phi_cycles() {
        let Kit {
            mut m,
            b,
            reads,
            writes,
            ..
        } = kit();
        let i32t = m.int(32);
        let (zero, one) = (m.i32(0), m.i32(1));
        let (head, exit) = (m.new_block(), m.new_block());
        m.terminate(b, Term::Br(head));
        // A counter that decides the branch, and a register that only
        // feeds itself round the loop.
        let count = m.phi(head, i32t);
        let idle = m.phi(head, i32t);
        let next = m.bin(head, Bin::Add, count, one);
        let idle_next = m.call(head, reads, vec![idle, one]);
        let more = m.cmp(head, pred::IULT, next, one);
        m.terminate(head, Term::CondBr(more, head, exit));
        m.set_phi(count, vec![(zero, b), (next, head)]);
        m.set_phi(idle, vec![(zero, b), (idle_next, head)]);
        m.call(exit, writes, vec![zero, one]);
        m.terminate(exit, Term::Ret);
        m.optimise(DEAD);
        assert_eq!(m.blocks[head].phis.len(), 1, "the counter");
        assert_eq!(body(&m, head), 2, "the step and the test");
        assert_eq!(body(&m, exit), 1);
        m.write();
    }

    #[test]
    fn wave_operations_have_no_effect_of_their_own() {
        let mut k = kit();
        let i32t = k.m.int(32);
        let fty = k.m.func_ty(i32t, vec![i32t, i32t]);
        let first = k.m.function(
            "dx.op.waveReadLaneFirst.i32",
            fty,
            Some(Attr::NoUnwind),
            false,
        );
        let barrier =
            k.m.function("dx.op.barrier", fty, Some(Attr::NoDuplicate), false);
        let one = k.m.i32(1);
        k.m.call(k.b, first, vec![one, one]);
        k.m.call(k.b, barrier, vec![one, one]);
        k.m.terminate(k.b, Term::Ret);
        k.m.optimise(DEAD);
        assert_eq!(body(&k.m, k.b), 1, "the barrier");
        // The declarations nothing calls any more are gone, and the call
        // that stayed names its function by the new number.
        let names: Vec<&str> = k.m.funcs.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["main", "dx.op.barrier"]);
        let Op::Call(f, _) = k.m.insts[k.m.blocks[k.b].body[0] as usize].op else {
            panic!("a call");
        };
        assert_eq!(k.m.funcs[f as usize].name, "dx.op.barrier");
        k.m.write();
    }

    /// The operands of each store left in block `b`.
    fn stores(m: &Module, b: usize) -> Vec<Vec<V>> {
        m.blocks[b]
            .body
            .iter()
            .filter_map(|&i| match &m.insts[i as usize].op {
                Op::Call(g, args) if m.funcs[*g as usize].name.contains("Store") => {
                    Some(args.clone())
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn constants_and_identities_fold() {
        let Kit {
            mut m,
            b,
            reads,
            writes,
            ..
        } = kit();
        let (i32t, f32t) = (m.int(32), m.float());
        let (zero, one, all) = (m.i32(0), m.i32(1), m.i32(u32::MAX));
        let x = m.call(b, reads, vec![one, one]);
        // x + 0, -1 & x, x >> 0, x * 1, x | x: all x.
        let a = m.bin(b, Bin::Add, x, zero);
        let a = m.bin(b, Bin::And, all, a);
        let a = m.bin(b, Bin::LShr, a, zero);
        let a = m.bin(b, Bin::Mul, a, one);
        let a = m.bin(b, Bin::Or, a, a);
        // There and back.
        let f = m.cast(b, Cast::Bitcast, a, f32t);
        let a = m.cast(b, Cast::Bitcast, f, i32t);
        // Constants: (262168 >> 16) & 127 = 4, 7 & 31 = 7, -8 >>s 1 = -4.
        let k = m.i32(262168);
        let sixteen = m.i32(16);
        let k = m.bin(b, Bin::LShr, k, sixteen);
        let k127 = m.i32(127);
        let k = m.bin(b, Bin::And, k, k127);
        let minus8 = m.i32(-8i32 as u32);
        let s = m.bin(b, Bin::AShr, minus8, one);
        // A shift by the width is left alone.
        let k32 = m.i32(32);
        let wide = m.bin(b, Bin::Shl, one, k32);
        // A select between a value and itself, and on a constant.
        let c = m.cmp(b, pred::IULT, zero, one);
        let sel = m.select(b, c, a, wide);
        let same = m.select(b, c, sel, sel);
        m.call(b, writes, vec![same, k]);
        m.call(b, writes, vec![s, wide]);
        m.terminate(b, Term::Ret);
        m.optimise(FOLD | DEAD);
        assert_eq!(body(&m, b), 4, "the read, the wide shift and two stores");
        let four = m.i32(4);
        let minus4 = m.i32(-4i32 as u32);
        let stores = stores(&m, b);
        assert_eq!(stores, [vec![x, four], vec![minus4, wide]]);
        m.write();
    }

    #[test]
    fn float_arithmetic_is_not_folded() {
        let Kit {
            mut m, b, writes, ..
        } = kit();
        let f32t = m.float();
        let fty = m.func_ty(f32t, vec![f32t, f32t]);
        let input = m.function("dx.op.loadInput.f32", fty, Some(Attr::ReadNone), false);
        let (zero, one, two) = (m.f32(0), m.f32(1.0f32.to_bits()), m.f32(2.0f32.to_bits()));
        let x = m.call(b, input, vec![zero, zero]);
        let y = m.call(b, input, vec![one, one]);
        let a = m.bin(b, Bin::Add, x, zero);
        let p = m.bin(b, Bin::Mul, a, one);
        // The same sum the other way round is another instruction.
        let xy = m.bin(b, Bin::Add, x, y);
        let yx = m.bin(b, Bin::Add, y, x);
        // Constants compare here: 1 < 2, and nothing equals a NaN.
        let nan = m.f32(f32::NAN.to_bits());
        let lt = m.cmp(b, pred::OLT, one, two);
        let eq = m.cmp(b, pred::OEQ, nan, nan);
        let une = m.cmp(b, pred::UNE, nan, one);
        let sel = m.select(b, lt, xy, yx);
        let sel = m.select(b, eq, p, sel);
        let sel = m.select(b, une, sel, p);
        m.call(b, writes, vec![sel, p]);
        m.terminate(b, Term::Ret);
        m.optimise(ALL);
        // Two inputs, x + 0.0, * 1.0, x + y and the store: y + x and the
        // selects are gone.
        assert_eq!(body(&m, b), 6);
        assert_eq!(stores(&m, b), [[xy, p]]);
        m.write();
    }

    /// entry: `c = x < y`, branch to `then` or `other`, which join.
    struct Diamond {
        k: Kit,
        x: V,
        y: V,
        c: V,
        then: usize,
        other: usize,
        join: usize,
    }

    fn diamond() -> Diamond {
        let mut k = kit();
        let (one, two) = (k.m.i32(1), k.m.i32(2));
        let x = k.m.call(k.b, k.reads, vec![one, one]);
        let y = k.m.call(k.b, k.reads, vec![two, two]);
        let c = k.m.cmp(k.b, pred::IULT, x, y);
        let (then, other, join) = (k.m.new_block(), k.m.new_block(), k.m.new_block());
        k.m.terminate(k.b, Term::CondBr(c, then, other));
        k.m.terminate(then, Term::Br(join));
        k.m.terminate(other, Term::Br(join));
        k.m.terminate(join, Term::Ret);
        Diamond {
            k,
            x,
            y,
            c,
            then,
            other,
            join,
        }
    }

    #[test]
    fn a_value_is_reused_below_its_block_and_not_beside_it() {
        let Diamond {
            k:
                Kit {
                    mut m,
                    b,
                    pure,
                    writes,
                    ..
                },
            x,
            y,
            then,
            other,
            join,
            ..
        } = diamond();
        // The entry's value again in a branch; a branch's value again in
        // the other branch and in the join (neither is on every path).
        let top = m.call(b, pure, vec![x, y]);
        m.call(b, writes, vec![top, top]);
        let again = m.call(then, pure, vec![x, y]);
        let side = m.bin(then, Bin::Add, y, x);
        m.call(then, writes, vec![again, side]);
        let beside = m.bin(other, Bin::Add, x, y);
        m.call(other, writes, vec![beside, beside]);
        let after = m.bin(join, Bin::Add, x, y);
        m.call(join, writes, vec![after, after]);
        m.optimise(REUSE);
        assert_eq!(stores(&m, then), [[top, side]]);
        assert_eq!(body(&m, then), 2);
        assert_eq!(body(&m, other), 2);
        assert_eq!(body(&m, join), 2);
        m.write();
    }

    #[test]
    fn a_branch_taken_says_what_its_condition_is() {
        let Diamond {
            k:
                Kit {
                    mut m,
                    b,
                    reads,
                    writes,
                    ..
                },
            x,
            y,
            c,
            then,
            other,
            join,
        } = diamond();
        let three = m.i32(3);
        let d = m.call(b, reads, vec![three, three]);
        let d = m.cmp(b, pred::NE, d, three);
        let both = m.bin(b, Bin::And, c, d);
        // Behind the branch: the condition again (a guard), its opposite
        // comparison, and a guarded write.
        let guard = m.bin(then, Bin::And, c, d);
        let old = m.select(then, guard, x, y);
        let not = m.cmp(then, pred::IUGE, x, y);
        let new = m.select(then, not, y, old);
        m.call(then, writes, vec![new, new]);
        let kept = m.select(other, c, x, y);
        m.call(other, writes, vec![kept, kept]);
        // After the join nothing is known.
        let open = m.select(join, c, x, y);
        m.call(join, writes, vec![open, open]);
        m.optimise(FOLD | FACTS);
        // then: select(d, x, y) and the store; other: y is stored.
        assert_eq!(body(&m, then), 2);
        let V::Inst(sel) = stores(&m, then)[0][0] else {
            panic!()
        };
        assert!(matches!(m.insts[sel as usize].op, Op::Select(g, a, z) if (g, a, z) == (d, x, y)));
        assert_eq!(stores(&m, other), [[y, y]]);
        assert_eq!(body(&m, join), 2);
        let _ = both;
        m.write();

        // Both terms of an `and` that held hold behind it.
        let Diamond {
            k:
                Kit {
                    mut m,
                    b,
                    reads,
                    writes,
                    ..
                },
            x,
            y,
            c,
            ..
        } = diamond();
        let three = m.i32(3);
        let d = m.call(b, reads, vec![three, three]);
        let d = m.cmp(b, pred::NE, d, three);
        let both = m.bin(b, Bin::And, c, d);
        let (inner, out) = (m.new_block(), m.new_block());
        m.terminate(b, Term::CondBr(both, inner, out));
        let a = m.select(inner, c, x, y);
        let z = m.select(inner, d, a, y);
        m.call(inner, writes, vec![z, z]);
        m.terminate(inner, Term::Br(out));
        // Where the `and` did not hold either term may.
        let w = m.select(out, d, x, y);
        m.call(out, writes, vec![w, w]);
        m.terminate(out, Term::Ret);
        m.optimise(FOLD | FACTS);
        assert_eq!(stores(&m, inner), [[x, x]]);
        assert_eq!(body(&m, out), 2);
        m.write();
    }

    #[test]
    fn a_branch_on_a_constant_goes_one_way() {
        let Diamond {
            k: Kit {
                mut m, b, writes, ..
            },
            x,
            y,
            c,
            then,
            other,
            join,
        } = diamond();
        let i32t = m.int(32);
        // Behind the branch the same test again: its other side is never
        // run, and the join behind it has one value.
        let (deep, never, meet) = (m.new_block(), m.new_block(), m.new_block());
        m.terminate(then, Term::CondBr(c, deep, never));
        m.terminate(deep, Term::Br(meet));
        m.call(never, writes, vec![y, y]);
        m.terminate(never, Term::Br(meet));
        let p = m.phi(meet, i32t);
        m.set_phi(p, vec![(x, deep), (y, never)]);
        m.call(meet, writes, vec![p, p]);
        m.terminate(meet, Term::Br(join));
        let q = m.phi(join, i32t);
        m.set_phi(q, vec![(p, meet), (y, other)]);
        m.call(join, writes, vec![q, q]);
        m.optimise(ALL);
        // `then -> deep -> meet` coalesces straight into `then -> join`.
        assert!(matches!(m.blocks[then].term, Some(Term::Br(t)) if t == join));
        assert_eq!(stores(&m, then), [[x, x]]);
        assert!(m.blocks[meet].phis.is_empty());
        assert_eq!(body(&m, deep), 0, "absorbed into then");
        assert_eq!(body(&m, meet), 0, "absorbed into then");
        assert_eq!(body(&m, never), 0, "emptied: nothing reaches it");
        let Op::Phi(incoming) = &m.insts[m.blocks[join].phis[0] as usize].op else {
            panic!()
        };
        assert_eq!(incoming, &vec![(x, then), (y, other)]);
        let _ = b;
        m.write();
    }

    #[test]
    fn a_read_is_reused_within_its_block_until_a_store() {
        let Diamond {
            k:
                Kit {
                    mut m,
                    b,
                    reads,
                    writes,
                    ..
                },
            x,
            y,
            then,
            ..
        } = diamond();
        let i32t = m.int(32);
        // The entry reads (1, 1) for x: again in the entry it is x; in the
        // next block it is read again.
        let one = m.i32(1);
        let again = m.call(b, reads, vec![one, one]);
        m.call(b, writes, vec![again, y]);
        let after = m.call(b, reads, vec![one, one]);
        let twice = m.call(b, reads, vec![one, one]);
        let sum = m.bin(b, Bin::Add, after, twice);
        m.call(b, writes, vec![sum, sum]);
        let below = m.call(then, reads, vec![one, one]);
        m.call(then, writes, vec![below, below]);
        // A constant buffer cannot change: one load for the function.
        let cfty = m.func_ty(i32t, vec![i32t, i32t]);
        let cb = m.function(
            "dx.op.cbufferLoadLegacy.i32",
            cfty,
            Some(Attr::ReadOnly),
            false,
        );
        let top = m.call(b, cb, vec![one, one]);
        m.call(b, writes, vec![top, top]);
        let under = m.call(then, cb, vec![one, one]);
        m.call(then, writes, vec![under, under]);
        m.optimise(REUSE | LOADS);
        let stores = stores(&m, b);
        assert_eq!(stores[0], [x, y], "the second read is the first");
        let V::Inst(sum) = stores[1][0] else { panic!() };
        assert!(
            matches!(m.insts[sum as usize].op, Op::Bin(Bin::Add, a, z) if a == after && z == after),
            "read again after the store, once"
        );
        assert_eq!(stores[2], [top, top]);
        assert_eq!(
            super::tests::stores(&m, then),
            [vec![below, below], vec![top, top]]
        );
        m.write();
    }

    #[test]
    fn a_join_of_one_value_and_two_equal_joins() {
        let Diamond {
            k: Kit { mut m, writes, .. },
            x,
            y,
            then,
            other,
            join,
            ..
        } = diamond();
        let i32t = m.int(32);
        let one = m.phi(join, i32t);
        m.set_phi(one, vec![(x, then), (x, other)]);
        let p = m.phi(join, i32t);
        m.set_phi(p, vec![(x, then), (y, other)]);
        let q = m.phi(join, i32t);
        m.set_phi(q, vec![(y, other), (x, then)]);
        m.call(join, writes, vec![one, p]);
        let sum = m.bin(join, Bin::Add, p, q);
        m.call(join, writes, vec![sum, q]);
        m.optimise(FOLD | REUSE);
        assert_eq!(
            m.blocks[join].phis,
            [match p {
                V::Inst(i) => i,
                _ => unreachable!(),
            }]
        );
        let stores = stores(&m, join);
        assert_eq!(stores[0], [x, p]);
        assert_eq!(stores[1][1], p);
        m.write();
    }

    // ---- the passes against an interpreter, on random programs ----

    /// Runs `m` on `inputs`: the stores it makes, in order (and how it
    /// ended). Reads a value before its definition ran: a panic.
    fn run(m: &Module, inputs: &[u32]) -> Vec<(String, Vec<u64>)> {
        let mut vals: Vec<Option<u64>> = vec![None; m.insts.len()];
        let mut memory = [0u64; 16];
        let mut trace = Vec::new();
        let eval = |vals: &[Option<u64>], v: V| -> u64 {
            match v {
                V::Inst(i) => vals[i as usize].expect("a value defined before its use"),
                V::Const(c) => {
                    match (&m.consts[c as usize].1, m.int_bits(m.consts[c as usize].0)) {
                        (Const::Int(x), Some(bits)) => *x as u64 & mask(bits),
                        (Const::Float(bits), _) => u64::from(*bits),
                        _ => 0,
                    }
                }
                _ => panic!("a global or function as a value"),
            }
        };
        let (mut b, mut from) = (0usize, usize::MAX);
        for _ in 0..4000 {
            let blk = &m.blocks[b];
            // Joins take their values together, before any is assigned.
            let joined: Vec<(u32, u64)> = blk
                .phis
                .iter()
                .map(|&p| {
                    let Op::Phi(incoming) = &m.insts[p as usize].op else {
                        panic!("a join")
                    };
                    let v = incoming
                        .iter()
                        .find(|x| x.1 == from)
                        .expect("a value for the edge taken");
                    (p, eval(&vals, v.0))
                })
                .collect();
            for (p, x) in joined {
                vals[p as usize] = Some(x);
            }
            for &i in &blk.body {
                let inst = &m.insts[i as usize];
                let bits = m.int_bits(inst.ty);
                let float = |x: u64| f32::from_bits(x as u32);
                let r = match &inst.op {
                    Op::Bin(op, x, y) => {
                        let (x, y) = (eval(&vals, *x), eval(&vals, *y));
                        match bits {
                            Some(bits) => {
                                let r = match op {
                                    Bin::Add => x.wrapping_add(y),
                                    Bin::Sub => x.wrapping_sub(y),
                                    Bin::Mul => x.wrapping_mul(y),
                                    Bin::And => x & y,
                                    Bin::Or => x | y,
                                    Bin::Xor => x ^ y,
                                    Bin::Shl => x << y,
                                    Bin::LShr => x >> y,
                                    Bin::AShr => (signed(bits, x) >> y) as u64,
                                    _ => panic!("no divisions here"),
                                };
                                r & mask(bits)
                            }
                            None => {
                                let (x, y) = (float(x), float(y));
                                let r = match op {
                                    Bin::Add => x + y,
                                    Bin::Sub => x - y,
                                    _ => x * y,
                                };
                                u64::from(r.to_bits())
                            }
                        }
                    }
                    Op::Cmp(p, x, y) => {
                        let wide = m.int_bits(m.type_of(*x));
                        let (x, y) = (eval(&vals, *x), eval(&vals, *y));
                        let holds = match wide {
                            Some(bits) => {
                                let (sx, sy) = (signed(bits, x), signed(bits, y));
                                match *p {
                                    pred::EQ => x == y,
                                    pred::NE => x != y,
                                    pred::IUGT => x > y,
                                    pred::IUGE => x >= y,
                                    pred::IULT => x < y,
                                    pred::IULE => x <= y,
                                    pred::SGT => sx > sy,
                                    pred::SGE => sx >= sy,
                                    pred::SLT => sx < sy,
                                    _ => sx <= sy,
                                }
                            }
                            None => {
                                let (x, y) = (float(x), float(y));
                                if x.is_nan() || y.is_nan() {
                                    p & 8 != 0
                                } else {
                                    (p & 1 != 0 && x == y)
                                        || (p & 2 != 0 && x > y)
                                        || (p & 4 != 0 && x < y)
                                }
                            }
                        };
                        u64::from(holds)
                    }
                    Op::Select(c, t, f) => {
                        if eval(&vals, *c) != 0 {
                            eval(&vals, *t)
                        } else {
                            eval(&vals, *f)
                        }
                    }
                    Op::Cast(op, x) => {
                        let from_bits = m.int_bits(m.type_of(*x));
                        let x = eval(&vals, *x);
                        match (op, from_bits, bits) {
                            (Cast::Bitcast, _, _) => x,
                            (Cast::ZExt, _, _) => x,
                            (Cast::SExt, Some(f), Some(t)) => signed(f, x) as u64 & mask(t),
                            (Cast::Trunc, _, Some(t)) => x & mask(t),
                            _ => panic!("a cast the generator does not make"),
                        }
                    }
                    Op::Call(f, args) => {
                        let a: Vec<u64> = args.iter().map(|&v| eval(&vals, v)).collect();
                        let name = m.funcs[*f as usize].name.as_str();
                        match name {
                            "dx.op.loadInput.i32" => {
                                u64::from(inputs[(a[0] ^ a[1]) as usize % inputs.len()])
                            }
                            "dx.op.unaryBits.i32" if a.len() == 2 && a[0] == 31 => {
                                u64::from((a[1] as u32).count_ones())
                            }
                            "dx.op.tertiary.i32" if a.len() == 4 && matches!(a[0], 51 | 52) => {
                                let width = (a[1] as u32) & 31;
                                let offset = (a[2] as u32) & 31;
                                let val = a[3] as u32;
                                let res = if width == 0 {
                                    0
                                } else if width + offset < 32 {
                                    let shl = val << (32 - width - offset);
                                    if a[0] == 51 {
                                        ((shl as i32) >> (32 - width)) as u32
                                    } else {
                                        shl >> (32 - width)
                                    }
                                } else if a[0] == 51 {
                                    ((val as i32) >> offset) as u32
                                } else {
                                    val >> offset
                                };
                                u64::from(res)
                            }
                            "dx.op.binary.i32" if a.len() == 3 && a[0] == 40 => a[1].min(a[2]),
                            "dx.op.binary.i32" => a[0].min(a[1]),
                            "dx.op.cbufferLoadLegacy.i32" => u64::from(
                                inputs[a[0] as usize % inputs.len()].rotate_left(a[1] as u32 & 31),
                            ),
                            "dx.op.bufferLoad.i32" => memory[(a[0] ^ a[1]) as usize % 16],
                            "dx.op.waveReadLaneFirst.i32" => a[0] ^ a[1],
                            _ => {
                                memory[a[0] as usize % 16] = a[1];
                                trace.push((name.to_owned(), a));
                                0
                            }
                        }
                    }
                    _ => panic!("an instruction the generator does not make"),
                };
                vals[i as usize] = Some(r);
            }
            from = b;
            b = match blk.term.expect("a terminator") {
                Term::Ret => {
                    trace.push(("ret".into(), Vec::new()));
                    return trace;
                }
                Term::Br(t) => t,
                Term::CondBr(c, t, f) => {
                    if eval(&vals, c) != 0 {
                        t
                    } else {
                        f
                    }
                }
            };
        }
        trace.push(("still running".into(), Vec::new()));
        trace
    }

    /// A random structured program over a few registers, as the lowering
    /// makes them: every register joined at every join, conditions tested
    /// again behind their branch, values computed again.
    struct Gen {
        k: Kit,
        rng: u64,
        regs: Vec<V>,
        conds: Vec<V>,
        cur: usize,
        input: V,
        table: V,
        wave: V,
        /// The operands of the block's last read (to read the place again,
        /// and to store to it).
        last: Option<(V, V)>,
    }

    impl Gen {
        fn next(&mut self, n: u64) -> u64 {
            self.rng ^= self.rng << 13;
            self.rng ^= self.rng >> 7;
            self.rng ^= self.rng << 17;
            (self.rng >> 11) % n
        }

        fn reg(&mut self) -> V {
            let n = self.next(self.regs.len() as u64) as usize;
            self.regs[n]
        }

        /// A register or a small constant.
        fn value(&mut self) -> V {
            match self.next(4) {
                0 => {
                    let k = [0u32, 1, 2, 31, u32::MAX, 0x8000_0000, 7][self.next(7) as usize];
                    self.k.m.i32(k)
                }
                _ => self.reg(),
            }
        }

        fn cond(&mut self) -> V {
            let c = self.cur;
            let made = match self.next(6) {
                0 if !self.conds.is_empty() => {
                    let n = self.next(self.conds.len() as u64) as usize;
                    return self.conds[n];
                }
                1 if self.conds.len() > 1 => {
                    let (a, b) = (
                        self.next(self.conds.len() as u64),
                        self.next(self.conds.len() as u64),
                    );
                    let op = [Bin::And, Bin::Or, Bin::Xor][self.next(3) as usize];
                    self.k
                        .m
                        .bin(c, op, self.conds[a as usize], self.conds[b as usize])
                }
                2 if !self.conds.is_empty() => {
                    let n = self.next(self.conds.len() as u64) as usize;
                    let t = self.k.m.bool(true);
                    self.k.m.bin(c, Bin::Xor, self.conds[n], t)
                }
                _ => {
                    let p = pred::EQ + self.next(10) as u8;
                    let (x, y) = (self.reg(), self.value());
                    self.k.m.cmp(c, p, x, y)
                }
            };
            self.conds.push(made);
            made
        }

        fn statement(&mut self) {
            let c = self.cur;
            let d = self.next(self.regs.len() as u64) as usize;
            let i32t = self.k.m.int(32);
            let f32t = self.k.m.float();
            let r = match self.next(14) {
                0..=3 => {
                    let op = [Bin::Add, Bin::Sub, Bin::Mul, Bin::And, Bin::Or, Bin::Xor]
                        [self.next(6) as usize];
                    let (x, y) = (self.value(), self.value());
                    self.k.m.bin(c, op, x, y)
                }
                4 => {
                    let op = [Bin::Shl, Bin::LShr, Bin::AShr][self.next(3) as usize];
                    let x = self.value();
                    let by = self.next(32) as u32;
                    let by = self.k.m.i32(by);
                    self.k.m.bin(c, op, x, by)
                }
                5 | 6 => {
                    // A guarded write: the old value where the guard fails.
                    let g = self.cond();
                    let x = self.value();
                    self.k.m.select(self.cur, g, x, self.regs[d])
                }
                7 => {
                    let (x, y) = (self.value(), self.value());
                    let f = [self.k.pure, self.input, self.table, self.wave][self.next(4) as usize];
                    self.k.m.call(c, f, vec![x, y])
                }
                8 | 9 => {
                    let again = self.next(2) == 0;
                    let (x, y) = match self.last {
                        Some(last) if again => last,
                        _ => (self.value(), self.value()),
                    };
                    self.last = Some((x, y));
                    self.k.m.call(c, self.k.reads, vec![x, y])
                }
                10 => {
                    // A store, half the time to the place read last.
                    let (mut x, y) = (self.value(), self.value());
                    let there = self.next(2) == 0;
                    if let Some((a, b)) = self.last
                        && there
                    {
                        x = self.k.m.bin(c, Bin::Xor, a, b);
                    }
                    self.k.m.call(c, self.k.writes, vec![x, y]);
                    return;
                }
                11 => {
                    // Float arithmetic, read back as bits.
                    let (x, y) = (self.value(), self.value());
                    let (x, y) = (
                        self.k.m.cast(c, Cast::Bitcast, x, f32t),
                        self.k.m.cast(c, Cast::Bitcast, y, f32t),
                    );
                    let op = [Bin::Add, Bin::Sub, Bin::Mul][self.next(3) as usize];
                    let f = self.k.m.bin(c, op, x, y);
                    if self.next(2) == 0 {
                        let p = self.next(16) as u8;
                        let t = self.k.m.cmp(c, p, f, y);
                        self.conds.push(t);
                    }
                    self.k.m.cast(c, Cast::Bitcast, f, i32t)
                }
                12 => {
                    let g = self.cond();
                    self.k.m.cast(self.cur, Cast::ZExt, g, i32t)
                }
                _ => {
                    let x = self.value();
                    let f = self.k.m.cast(c, Cast::Bitcast, x, f32t);
                    self.k.m.cast(c, Cast::Bitcast, f, i32t)
                }
            };
            self.regs[d] = r;
        }

        fn code(&mut self, depth: u32) {
            for _ in 0..1 + self.next(6) {
                match self.next(8) {
                    0 | 1 if depth > 0 => self.branch(depth - 1),
                    2 if depth > 0 => self.repeat(depth - 1),
                    _ => self.statement(),
                }
            }
        }

        /// if / else, every register joined.
        fn branch(&mut self, depth: u32) {
            let c = self.cond();
            let i32t = self.k.m.int(32);
            let (then, other, join) = (
                self.k.m.new_block(),
                self.k.m.new_block(),
                self.k.m.new_block(),
            );
            self.k.m.terminate(self.cur, Term::CondBr(c, then, other));
            let (before, known) = (self.regs.clone(), self.conds.len());
            self.cur = then;
            self.last = None;
            self.code(depth);
            let (then_regs, then_end) = (std::mem::replace(&mut self.regs, before), self.cur);
            self.k.m.terminate(then_end, Term::Br(join));
            self.conds.truncate(known);
            self.cur = other;
            self.last = None;
            if self.next(3) != 0 {
                self.code(depth);
            }
            let other_end = self.cur;
            self.k.m.terminate(other_end, Term::Br(join));
            self.conds.truncate(known);
            for (r, &t) in then_regs.iter().enumerate() {
                let p = self.k.m.phi(join, i32t);
                self.k
                    .m
                    .set_phi(p, vec![(t, then_end), (self.regs[r], other_end)]);
                self.regs[r] = p;
            }
            self.cur = join;
            self.last = None;
        }

        /// A loop that runs at most a few times, every register joined at
        /// its head.
        fn repeat(&mut self, depth: u32) {
            let i32t = self.k.m.int(32);
            let (head, exit) = (self.k.m.new_block(), self.k.m.new_block());
            let before = self.cur;
            self.k.m.terminate(before, Term::Br(head));
            let entering = self.regs.clone();
            let joins: Vec<V> = (0..self.regs.len())
                .map(|_| self.k.m.phi(head, i32t))
                .collect();
            let count = self.k.m.phi(head, i32t);
            self.regs = joins.clone();
            let known = self.conds.len();
            self.cur = head;
            self.last = None;
            self.code(depth);
            let one = self.k.m.i32(1);
            let next = self.k.m.bin(self.cur, Bin::Add, count, one);
            let limit = 1 + self.next(3) as u32;
            let limit = self.k.m.i32(limit);
            let mut more = self.k.m.cmp(self.cur, pred::IULT, next, limit);
            if self.next(2) == 0 {
                let c = self.cond();
                more = self.k.m.bin(self.cur, Bin::And, more, c);
            }
            let latch = self.cur;
            self.k.m.terminate(latch, Term::CondBr(more, head, exit));
            for (r, &p) in joins.iter().enumerate() {
                self.k
                    .m
                    .set_phi(p, vec![(entering[r], before), (self.regs[r], latch)]);
            }
            let zero = self.k.m.i32(0);
            self.k.m.set_phi(count, vec![(zero, before), (next, latch)]);
            self.conds.truncate(known);
            self.cur = exit;
            self.last = None;
        }
    }

    fn random_program(seed: u64) -> Module {
        let mut k = kit();
        let i32t = k.m.int(32);
        let fty = k.m.func_ty(i32t, vec![i32t, i32t]);
        let input =
            k.m.function("dx.op.loadInput.i32", fty, Some(Attr::ReadNone), false);
        let table = k.m.function(
            "dx.op.cbufferLoadLegacy.i32",
            fty,
            Some(Attr::ReadOnly),
            false,
        );
        let wave = k.m.function(
            "dx.op.waveReadLaneFirst.i32",
            fty,
            Some(Attr::NoUnwind),
            false,
        );
        let b = k.b;
        let mut g = Gen {
            k,
            rng: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
            regs: Vec::new(),
            conds: Vec::new(),
            cur: b,
            input,
            table,
            wave,
            last: None,
        };
        for r in 0..5 {
            let (x, y) = (g.k.m.i32(r), g.k.m.i32(r * 3));
            let v = g.k.m.call(b, input, vec![x, y]);
            g.regs.push(v);
        }
        g.code(3);
        g.code(2);
        // Every register is read at the end.
        for r in 0..g.regs.len() {
            let at = g.k.m.i32(r as u32);
            g.k.m.call(g.cur, g.k.writes, vec![at, g.regs[r]]);
        }
        g.k.m.terminate(g.cur, Term::Ret);
        g.k.m
    }

    #[test]
    fn every_pass_leaves_what_random_programs_store() {
        let mut removed = 0;
        for seed in 1..=400u64 {
            let plain = random_program(seed);
            let inputs: Vec<Vec<u32>> = (0..6u32)
                .map(|n| {
                    (0..7u32)
                        .map(|i| match n {
                            0 => 0,
                            1 => i,
                            2 => u32::MAX - i,
                            _ => {
                                (seed as u32 ^ n)
                                    .wrapping_mul(0x9E37_79B9)
                                    .rotate_left(i * 5)
                                    ^ (i << 28)
                            }
                        })
                        .collect()
                })
                .collect();
            let expected: Vec<_> = inputs.iter().map(|i| run(&plain, i)).collect();
            let written: usize = plain
                .blocks
                .iter()
                .map(|b| b.body.len() + b.phis.len())
                .sum();
            for passes in [
                DEAD,
                FOLD,
                REUSE,
                FACTS,
                LOADS,
                LICM,
                BARRIERS,
                INT_RANGE,
                IDIOMS,
                FOLD | FACTS,
                FOLD | REUSE | DEAD,
                LOADS | LICM | BARRIERS,
                INT_RANGE | IDIOMS | DEAD,
                DEFAULT,
                ALL,
            ] {
                let mut m = random_program(seed);
                m.optimise(passes);
                for (i, want) in inputs.iter().zip(&expected) {
                    assert_eq!(&run(&m, i), want, "seed {seed}, passes {passes}");
                }
                if passes == ALL {
                    let left: usize = m.blocks.iter().map(|b| b.body.len() + b.phis.len()).sum();
                    removed += written - left;
                }
                m.write();
            }
        }
        // The programs are of the wasteful kind: the passes find work.
        assert!(removed > 4000, "{removed} instructions removed");
    }

    #[test]
    fn extended_fold_algebraic_bitwise_shifts_and_strength_reduction() {
        let Kit {
            mut m,
            b,
            reads,
            writes,
            ..
        } = kit();
        let (k0, k1, k2, k3, k4, k5, k6, k8, k16, k20, k32) = (
            m.i32(0),
            m.i32(1),
            m.i32(2),
            m.i32(3),
            m.i32(4),
            m.i32(5),
            m.i32(6),
            m.i32(8),
            m.i32(16),
            m.i32(20),
            m.i32(32),
        );
        let x = m.call(b, reads, vec![k1, k1]);
        let y = m.call(b, reads, vec![k2, k2]);

        // x - x => 0, x ^ x => 0, (x ^ c) ^ c => x
        let sub_self = m.bin(b, Bin::Sub, x, x);
        let xor_self = m.bin(b, Bin::Xor, x, x);
        let xc = m.bin(b, Bin::Xor, x, k5);
        let xcc = m.bin(b, Bin::Xor, xc, k5);
        // (x + c1) + c2 => x + (c1 + c2), (x + c) - c => x, (x - c1) - c2 => x - (c1 + c2)
        let add1 = m.bin(b, Bin::Add, x, k3);
        let add2 = m.bin(b, Bin::Add, add1, k4);
        let add_cancel = m.bin(b, Bin::Sub, add1, k3);
        let sub1 = m.bin(b, Bin::Sub, x, k3);
        let sub2 = m.bin(b, Bin::Sub, sub1, k4);
        let wrap_hi = m.i32(u32::MAX);
        let wrap1 = m.bin(b, Bin::Add, x, wrap_hi);
        let wrap_zero = m.bin(b, Bin::Add, wrap1, k1);
        // (x & c1) & c2 => x & (c1 & c2), (x | c1) | c2 => x | (c1 | c2)
        let m0f = m.i32(0x0F);
        let m3c = m.i32(0x3C);
        let and1 = m.bin(b, Bin::And, x, m0f);
        let and2 = m.bin(b, Bin::And, and1, m3c);
        let or1 = m.bin(b, Bin::Or, x, m0f);
        let or2 = m.bin(b, Bin::Or, or1, m3c);
        // Shifts: (x << 3) << 4 => x << 7, (x >>u 5) >>u 6 => x >>u 11, (x << 20) << 20 => 0
        let shl1 = m.bin(b, Bin::Shl, x, k3);
        let shl2 = m.bin(b, Bin::Shl, shl1, k4);
        let lshr1 = m.bin(b, Bin::LShr, x, k5);
        let lshr2 = m.bin(b, Bin::LShr, lshr1, k6);
        let shl_ov1 = m.bin(b, Bin::Shl, x, k20);
        let shl_ov2 = m.bin(b, Bin::Shl, shl_ov1, k20);
        // Negative control: shift by >= 32 must NOT fold.
        let bad_sh = m.bin(b, Bin::Shl, x, k32);
        let bad_sh2 = m.bin(b, Bin::Shl, bad_sh, k1);
        // Strength reduction: x * 8 => x << 3, x /u 8 => x >>u 3, x %u 16 => x & 15, x %u 1 => 0
        let mul_p2 = m.bin(b, Bin::Mul, x, k8);
        let udiv_p2 = m.bin(b, Bin::UDiv, x, k8);
        let urem_p2 = m.bin(b, Bin::URem, x, k16);
        let urem_1 = m.bin(b, Bin::URem, x, k1);
        // Negative controls: x * 6, x /s 8, x /u 0, x %u 0 must stay as written.
        let mul_6 = m.bin(b, Bin::Mul, y, k6);
        let sdiv_8 = m.bin(b, Bin::SDiv, y, k8);
        let udiv_0 = m.bin(b, Bin::UDiv, y, k0);
        let urem_0 = m.bin(b, Bin::URem, y, k0);

        for (p, q) in [
            (sub_self, xor_self),
            (xcc, add_cancel),
            (add2, sub2),
            (wrap_zero, and2),
            (or2, shl2),
            (lshr2, shl_ov2),
            (bad_sh2, mul_p2),
            (udiv_p2, urem_p2),
            (urem_1, mul_6),
            (sdiv_8, udiv_0),
            (urem_0, k0),
        ] {
            m.call(b, writes, vec![p, q]);
        }
        m.terminate(b, Term::Ret);
        m.optimise(FOLD | DEAD);

        let st = stores(&m, b);
        assert_eq!(st[0], [k0, k0], "x - x and x ^ x fold to 0");
        assert_eq!(st[1], [x, x], "(x ^ c) ^ c and (x + c) - c fold to x");
        assert_eq!(st[3][0], x, "(x + 0xFFFF_FFFF) + 1 wraps to x");
        assert_eq!(st[5][1], k0, "(x << 20) << 20 folds to 0");
        assert_eq!(st[8][0], k0, "x %u 1 folds to 0");

        let k7 = m.i32(7);
        let k11 = m.i32(11);
        let k15 = m.i32(15);
        let k0c = m.i32(0x0C);
        let k3f = m.i32(0x3F);
        let inst_op = |v: V| match v {
            V::Inst(id) => m.insts[id as usize].op.clone(),
            other => panic!("expected inst, got {other:?}"),
        };
        assert!(matches!(inst_op(st[2][0]), Op::Bin(Bin::Add, a, c) if a == x && c == k7));
        assert!(matches!(inst_op(st[2][1]), Op::Bin(Bin::Sub, a, c) if a == x && c == k7));
        assert!(matches!(inst_op(st[3][1]), Op::Bin(Bin::And, a, c) if a == x && c == k0c));
        assert!(matches!(inst_op(st[4][0]), Op::Bin(Bin::Or, a, c) if a == x && c == k3f));
        assert!(matches!(inst_op(st[4][1]), Op::Bin(Bin::Shl, a, c) if a == x && c == k7));
        assert!(matches!(inst_op(st[5][0]), Op::Bin(Bin::LShr, a, c) if a == x && c == k11));
        assert!(matches!(inst_op(st[6][0]), Op::Bin(Bin::Shl, a, c) if a == bad_sh && c == k1));
        assert!(matches!(inst_op(st[6][1]), Op::Bin(Bin::Shl, a, c) if a == x && c == k3));
        assert!(matches!(inst_op(st[7][0]), Op::Bin(Bin::LShr, a, c) if a == x && c == k3));
        assert!(matches!(inst_op(st[7][1]), Op::Bin(Bin::And, a, c) if a == x && c == k15));
        assert!(matches!(inst_op(st[8][1]), Op::Bin(Bin::Mul, a, c) if a == y && c == k6));
        assert!(matches!(inst_op(st[9][0]), Op::Bin(Bin::SDiv, a, c) if a == y && c == k8));
        assert!(matches!(inst_op(st[9][1]), Op::Bin(Bin::UDiv, a, c) if a == y && c == k0));
        assert!(matches!(inst_op(st[10][0]), Op::Bin(Bin::URem, a, c) if a == y && c == k0));
        m.write();
    }

    #[test]
    fn shift_mask_mul_complement_and_absorption_fold() {
        let Kit {
            mut m,
            b,
            reads,
            writes,
            ..
        } = kit();
        let k0 = m.i32(0);
        let k1 = m.i32(1);
        let k2 = m.i32(2);
        let k3 = m.i32(3);
        let k4 = m.i32(4);
        let k6 = m.i32(6);
        let k24 = m.i32(24);
        let k32 = m.i32(32);
        let kall = m.i32(u32::MAX);
        let m_ff = m.i32(0xFF);
        let m_lo2 = m.i32(3);
        let m_not3 = m.i32(!3u32);
        let m_hi8 = m.i32(0xFF00_0000);
        let m_mid = m.i32(0x0000_00F0);
        let m_keep30 = m.i32(0x3FFF_FFFF);

        let x = m.call(b, reads, vec![k1, k1]);
        let y = m.call(b, reads, vec![k2, k2]);

        // Shift-then-mask:
        let shl_zero = {
            let s = m.bin(b, Bin::Shl, x, k2);
            m.bin(b, Bin::And, s, m_lo2) // (x << 2) & 3 => 0
        };
        let shl_keep = {
            let s = m.bin(b, Bin::Shl, x, k2);
            m.bin(b, Bin::And, s, m_not3) // (x << 2) & ~3 => x << 2
        };
        let lshr_zero = {
            let s = m.bin(b, Bin::LShr, x, k24);
            m.bin(b, Bin::And, s, m_hi8) // (x >>u 24) & 0xFF00_0000 => 0
        };
        let lshr_keep = {
            let s = m.bin(b, Bin::LShr, x, k24);
            m.bin(b, Bin::And, s, m_ff) // (x >>u 24) & 0xFF => x >>u 24
        };
        // Mask-then-shift:
        let and_lshr_zero = {
            let a = m.bin(b, Bin::And, x, m_lo2);
            m.bin(b, Bin::LShr, a, k2) // (x & 3) >>u 2 => 0
        };
        let and_lshr_keep = {
            let a = m.bin(b, Bin::And, x, m_not3);
            m.bin(b, Bin::LShr, a, k2) // (x & ~3) >>u 2 => x >>u 2
        };
        let and_shl_zero = {
            let a = m.bin(b, Bin::And, x, m_hi8);
            m.bin(b, Bin::Shl, a, k24) // (x & 0xFF00_0000) << 24 => 0
        };
        let and_shl_keep = {
            let a = m.bin(b, Bin::And, x, m_keep30);
            m.bin(b, Bin::Shl, a, k2) // (x & 0x3FFF_FFFF) << 2 => x << 2
        };
        // Masked OR / AND:
        let or_and_const = {
            let o = m.bin(b, Bin::Or, x, m_ff);
            m.bin(b, Bin::And, o, m_lo2) // (x | 0xFF) & 3 => 3
        };
        let or_and_drop = {
            let o = m.bin(b, Bin::Or, x, m_lo2);
            m.bin(b, Bin::And, o, m_not3) // (x | 3) & ~3 => x & ~3
        };
        let and_or_drop = {
            let a = m.bin(b, Bin::And, x, m_not3);
            m.bin(b, Bin::Or, a, m_lo2) // (x & ~3) | 3 => x | 3
        };
        // Associative mul and mul-of-shl:
        let mul_mul = {
            let t = m.bin(b, Bin::Mul, x, k3);
            m.bin(b, Bin::Mul, t, k6) // (x * 3) * 6 => x * 18
        };
        let mul_shl = {
            let s = m.bin(b, Bin::Shl, x, k2);
            m.bin(b, Bin::Mul, s, k3) // (x << 2) * 3 => x * 12
        };
        let mul_wrap_one = {
            let inv3 = m.i32(0xAAAA_AAAB);
            let t = m.bin(b, Bin::Mul, x, k3);
            m.bin(b, Bin::Mul, t, inv3) // (x * 3) * 0xAAAAAAAB => x (mod 2^32)
        };
        let mul_wrap_zero = {
            let k_half = m.i32(0x8000_0000);
            let t = m.bin(b, Bin::Mul, x, k6);
            m.bin(b, Bin::Mul, t, k_half) // (x * 6) * 2^31 => 0 (mod 2^32)
        };
        // Complement & absorption (32-bit and 1-bit):
        let not_x = m.bin(b, Bin::Xor, x, kall);
        let and_not = m.bin(b, Bin::And, x, not_x);
        let or_not = m.bin(b, Bin::Or, not_x, x);
        let absorb_and = {
            let o = m.bin(b, Bin::Or, x, y);
            m.bin(b, Bin::And, o, x) // (x | y) & x => x
        };
        let absorb_or = {
            let a = m.bin(b, Bin::And, y, x);
            m.bin(b, Bin::Or, x, a) // x | (y & x) => x
        };
        let cmp = m.cmp(b, pred::NE, x, y);
        let k_true = m.bool(true);
        let not_cmp = m.bin(b, Bin::Xor, cmp, k_true);
        let b_and_not = m.bin(b, Bin::And, cmp, not_cmp);
        let b_or_not = m.bin(b, Bin::Or, cmp, not_cmp);
        let i32t = m.int(32);
        let z_and = m.cast(b, Cast::ZExt, b_and_not, i32t);
        let z_or = m.cast(b, Cast::ZExt, b_or_not, i32t);

        // Negative controls: partial masks and shift >= 32 must stay intact.
        let neg_shl_and = {
            let s = m.bin(b, Bin::Shl, y, k2);
            m.bin(b, Bin::And, s, m_mid)
        };
        let neg_and_lshr = {
            let a = m.bin(b, Bin::And, y, m_mid);
            m.bin(b, Bin::LShr, a, k2)
        };
        let neg_bad_sh = {
            let s = m.bin(b, Bin::Shl, y, k32);
            m.bin(b, Bin::And, s, m_lo2)
        };
        let neg_or_and = {
            let o = m.bin(b, Bin::Or, y, m_lo2);
            m.bin(b, Bin::And, o, m_ff)
        };

        for (p, q) in [
            (shl_zero, shl_keep),
            (lshr_zero, lshr_keep),
            (and_lshr_zero, and_lshr_keep),
            (and_shl_zero, and_shl_keep),
            (or_and_const, or_and_drop),
            (and_or_drop, mul_mul),
            (mul_shl, mul_wrap_one),
            (mul_wrap_zero, and_not),
            (or_not, absorb_and),
            (absorb_or, z_and),
            (z_or, neg_shl_and),
            (neg_and_lshr, neg_bad_sh),
            (neg_or_and, k4),
        ] {
            m.call(b, writes, vec![p, q]);
        }
        m.terminate(b, Term::Ret);
        m.optimise(FOLD | DEAD);

        let st = stores(&m, b);
        let k12 = m.i32(12);
        let k18 = m.i32(18);
        let inst_op = |v: V| match v {
            V::Inst(id) => m.insts[id as usize].op.clone(),
            other => panic!("expected inst, got {other:?}"),
        };
        assert_eq!(st[0][0], k0, "(x << 2) & 3 => 0");
        assert!(matches!(inst_op(st[0][1]), Op::Bin(Bin::Shl, a, s) if a == x && s == k2));
        assert_eq!(st[1][0], k0, "(x >>u 24) & 0xFF00_0000 => 0");
        assert!(matches!(inst_op(st[1][1]), Op::Bin(Bin::LShr, a, s) if a == x && s == k24));
        assert_eq!(st[2][0], k0, "(x & 3) >>u 2 => 0");
        assert!(matches!(inst_op(st[2][1]), Op::Bin(Bin::LShr, a, s) if a == x && s == k2));
        assert_eq!(st[3][0], k0, "(x & 0xFF00_0000) << 24 => 0");
        assert!(matches!(inst_op(st[3][1]), Op::Bin(Bin::Shl, a, s) if a == x && s == k2));
        assert_eq!(st[4][0], m_lo2, "(x | 0xFF) & 3 => 3");
        assert!(matches!(inst_op(st[4][1]), Op::Bin(Bin::And, a, c) if a == x && c == m_not3));
        assert!(matches!(inst_op(st[5][0]), Op::Bin(Bin::Or, a, c) if a == x && c == m_lo2));
        assert!(matches!(inst_op(st[5][1]), Op::Bin(Bin::Mul, a, c) if a == x && c == k18));
        assert!(matches!(inst_op(st[6][0]), Op::Bin(Bin::Mul, a, c) if a == x && c == k12));
        assert_eq!(st[6][1], x, "(x * 3) * inv(3) => x");
        assert_eq!(st[7][0], k0, "(x * 6) * 2^31 => 0");
        assert_eq!(st[7][1], k0, "x & ~x => 0");
        assert_eq!(st[8][0], kall, "~x | x => -1");
        assert_eq!(st[8][1], x, "(x | y) & x => x");
        assert_eq!(st[9][0], x, "x | (y & x) => x");
        assert_eq!(st[9][1], k0, "zext(b & !b) => 0");
        assert_eq!(st[10][0], k1, "zext(b | !b) => 1");
        // Negative controls remain unsimplified:
        assert!(matches!(inst_op(st[10][1]), Op::Bin(Bin::And, V::Inst(_), c) if c == m_mid));
        assert!(matches!(inst_op(st[11][0]), Op::Bin(Bin::LShr, V::Inst(_), s) if s == k2));
        assert!(matches!(inst_op(st[11][1]), Op::Bin(Bin::And, V::Inst(_), c) if c == m_lo2));
        assert!(matches!(inst_op(st[12][0]), Op::Bin(Bin::And, V::Inst(_), c) if c == m_ff));
        m.write();
    }

    #[test]
    fn compare_select_zext_fold_and_nan_safety() {
        let Kit {
            mut m,
            b,
            reads,
            writes,
            ..
        } = kit();
        let (i32t, f32t) = (m.int(32), m.float());
        let (k0, k1, k2, k10, k20, k30) = (
            m.i32(0),
            m.i32(1),
            m.i32(2),
            m.i32(10),
            m.i32(20),
            m.i32(30),
        );
        let (t, f) = (m.bool(true), m.bool(false));
        let x = m.call(b, reads, vec![k1, k1]);
        let y = m.call(b, reads, vec![k2, k2]);
        let xf = m.cast(b, Cast::Bitcast, x, f32t);
        let yf = m.cast(b, Cast::Bitcast, y, f32t);

        // xor(icmp(IULT, x, y), true) => icmp(IUGE, x, y)
        let ic = m.cmp(b, pred::IULT, x, y);
        let nic = m.bin(b, Bin::Xor, ic, t);
        // Canonical REUSE: `icmp(IULE, y, x)` equals `icmp(IUGE, x, y)`!
        let mir_ic = m.cmp(b, pred::IULE, y, x);
        // xor(fcmp(OLT, xf, yf), true) => fcmp(UGE, xf, yf)
        let fc = m.cmp(b, pred::OLT, xf, yf);
        let nfc = m.bin(b, Bin::Xor, fc, t);
        // Canonical float REUSE: `fcmp(ULE, yf, xf)` equals `fcmp(UGE, xf, yf)`!
        let mir_fc = m.cmp(b, pred::ULE, yf, xf);
        // Negative control (AMD driver): xor(fcmp(UEQ, xf, yf), true) MUST NOT become fcmp(ONE)!
        let ueq = m.cmp(b, pred::UEQ, xf, yf);
        let nueq = m.bin(b, Bin::Xor, ueq, t);
        // Negative control (NaN): fcmp(OEQ, xf, xf) MUST NOT fold to true!
        let nan_eq = m.cmp(b, pred::OEQ, xf, xf);
        let nan_une = m.cmp(b, pred::UNE, xf, xf);

        // select(xor(opaque_bool, true), x, y) => select(opaque_bool, y, x)
        let i1t = m.int(1);
        let opaque_b = m.cast(b, Cast::Trunc, x, i1t);
        let not_opaque = m.bin(b, Bin::Xor, opaque_b, t);
        let sel_flip = m.select(b, not_opaque, x, y);
        // Boolean selects:
        let c2 = m.cmp(b, pred::EQ, x, k10);
        let b2 = m.cmp(b, pred::EQ, y, k20);
        let sel_or = m.select(b, c2, t, b2);
        let sel_and = m.select(b, c2, b2, f);
        let sel_not = m.select(b, c2, f, t);
        // icmp (select(c, k10, k20), k)
        let sel_k = m.select(b, c2, k10, k20);
        let eq_10 = m.cmp(b, pred::EQ, sel_k, k10);
        let eq_20 = m.cmp(b, pred::EQ, sel_k, k20);
        let eq_30 = m.cmp(b, pred::EQ, sel_k, k30);
        // icmp (zext i1 c2, 0/1) & and(zext i1 c2, 1/2)
        let z = m.cast(b, Cast::ZExt, c2, i32t);
        let z_eq0 = m.cmp(b, pred::EQ, z, k0);
        let z_eq1 = m.cmp(b, pred::EQ, z, k1);
        let z_ne1 = m.cmp(b, pred::NE, k1, z);
        let z_and1 = m.bin(b, Bin::And, z, k1);
        let z_and2 = m.bin(b, Bin::And, z, k2);

        let w = |m: &mut Module, v: V| m.cast(b, Cast::ZExt, v, i32t);
        let vals = [
            (w(&mut m, nic), w(&mut m, mir_ic)),
            (w(&mut m, nfc), w(&mut m, mir_fc)),
            (w(&mut m, nueq), w(&mut m, nan_eq)),
            (w(&mut m, nan_une), sel_flip),
            (w(&mut m, sel_or), w(&mut m, sel_and)),
            (w(&mut m, sel_not), w(&mut m, eq_10)),
            (w(&mut m, eq_20), w(&mut m, eq_30)),
            (w(&mut m, z_eq0), w(&mut m, z_eq1)),
            (w(&mut m, z_ne1), z_and1),
            (z_and2, k0),
        ];
        for (p, q) in vals {
            m.call(b, writes, vec![p, q]);
        }
        m.terminate(b, Term::Ret);
        m.optimise(FOLD | REUSE | DEAD);

        // Verify exact semantic equivalence with NaN, -0.0, +0.0, finite inputs via interpreter.
        let st = stores(&m, b);
        assert_eq!(st[0][0], st[0][1], "icmp IUGE(x,y) merges with IULE(y,x)");
        assert_eq!(st[1][0], st[1][1], "fcmp UGE(xf,yf) merges with ULE(yf,xf)");
        // Check that `pred::ONE` never appears anywhere in the module.
        for &id in &m.blocks[b].body {
            if let Op::Cmp(p, _, _) = m.insts[id as usize].op {
                assert_ne!(p, pred::ONE, "must never emit fcmp ONE (AMD driver bug)");
            }
        }
        // Check `nan_eq` and `nan_une` did NOT fold to constants.
        assert!(matches!(st[2][1], V::Inst(_)), "fcmp OEQ(xf, xf) must stay");
        assert!(matches!(st[3][0], V::Inst(_)), "fcmp UNE(xf, xf) must stay");
        // Check `sel_flip` became `select(opaque_b, y, x)` (not using `not_opaque`).
        let V::Inst(sf) = st[3][1] else { panic!() };
        assert!(
            matches!(m.insts[sf as usize].op, Op::Select(c, a, z) if (c, a, z) == (opaque_b, y, x))
        );
        // Check boolean selects lowered to `Or`, `And`, and `Cmp(NE, x, k10)`.
        let unwrap_zext = |v: V| match v {
            V::Inst(id) => match m.insts[id as usize].op {
                Op::Cast(Cast::ZExt, inner) => inner,
                _ => panic!("expected zext, got {:?}", m.insts[id as usize].op),
            },
            _ => panic!("expected inst, got {v:?}"),
        };
        let V::Inst(or_id) = unwrap_zext(st[4][0]) else { panic!() };
        assert!(matches!(m.insts[or_id as usize].op, Op::Bin(Bin::Or, a, b) if (a, b) == (c2, b2)));
        let V::Inst(and_id) = unwrap_zext(st[4][1]) else { panic!() };
        assert!(matches!(m.insts[and_id as usize].op, Op::Bin(Bin::And, a, b) if (a, b) == (c2, b2)));
        let V::Inst(not_id) = unwrap_zext(st[5][0]) else { panic!() };
        assert!(matches!(m.insts[not_id as usize].op, Op::Cmp(pred::NE, a, k) if (a, k) == (x, k10)));
        assert_eq!(unwrap_zext(st[5][1]), c2, "eq(select(c2,10,20),10) => c2");
        assert_eq!(unwrap_zext(st[6][0]), V::Inst(not_id), "eq(select(c2,10,20),20) => !c2");
        assert_eq!(st[6][1], k0, "eq(select(c2,10,20),30) => false");
        assert_eq!(unwrap_zext(st[7][0]), V::Inst(not_id), "eq(zext c2, 0) => !c2");
        assert_eq!(unwrap_zext(st[7][1]), c2, "eq(zext c2, 1) => c2");
        assert_eq!(unwrap_zext(st[8][0]), V::Inst(not_id), "ne(1, zext c2) => !c2");
        assert_eq!(st[8][1], z, "and(zext c2, 1) => zext c2");
        assert_eq!(st[9][0], k0, "and(zext c2, 2) => 0");
        m.write();
    }

    #[test]
    fn fcmp_opposite_matches_ieee754_for_all_predicates_including_nans() {
        let samples = [
            0.0f32.to_bits(),
            (-0.0f32).to_bits(),
            1.0f32.to_bits(),
            (-2.5f32).to_bits(),
            f32::INFINITY.to_bits(),
            f32::NEG_INFINITY.to_bits(),
            f32::NAN.to_bits(),
            0x7F80_0001u32, // sNaN
        ];
        for p in 0..=15u8 {
            let build = || {
                let mut k = kit();
                let (i32t, f32t) = (k.m.int(32), k.m.float());
                let fty = k.m.func_ty(i32t, vec![i32t, i32t]);
                let inp = k.m.function("dx.op.loadInput.i32", fty, Some(Attr::ReadNone), false);
                let (k0, k1) = (k.m.i32(0), k.m.i32(1));
                let a = k.m.call(k.b, inp, vec![k0, k0]);
                let b = k.m.call(k.b, inp, vec![k1, k0]);
                let af = k.m.cast(k.b, Cast::Bitcast, a, f32t);
                let bf = k.m.cast(k.b, Cast::Bitcast, b, f32t);
                let c = k.m.cmp(k.b, p, af, bf);
                let yes = k.m.bool(true);
                let nc = k.m.bin(k.b, Bin::Xor, c, yes);
                let z = k.m.cast(k.b, Cast::ZExt, nc, i32t);
                k.m.call(k.b, k.writes, vec![k0, z]);
                k.m.terminate(k.b, Term::Ret);
                k.m
            };
            let plain = build();
            let mut opt = build();
            opt.optimise(FOLD | REUSE | DEAD);
            for &x in &samples {
                for &y in &samples {
                    assert_eq!(
                        run(&opt, &[x, y]),
                        run(&plain, &[x, y]),
                        "pred {p}, x={x:#x}, y={y:#x}"
                    );
                }
            }
        }
    }

    #[test]
    fn canonical_facts_propagate_flipped_comparisons() {
        let Diamond {
            k: Kit { mut m, writes, .. },
            x,
            y,
            then,
            other,
            ..
        } = diamond();
        // Entry branches on `x <u y`.
        // In `then`: `y >u x` is true, `y <=u x` is false, `x >=u y` is false.
        let flipped_true = m.cmp(then, pred::IUGT, y, x);
        let flipped_false = m.cmp(then, pred::IULE, y, x);
        let s1 = m.select(then, flipped_true, x, y);
        let s2 = m.select(then, flipped_false, x, y);
        m.call(then, writes, vec![s1, s2]);
        // In `other`: `y <=u x` is true, `y >u x` is false.
        let o1 = m.cmp(other, pred::IULE, y, x);
        let o2 = m.cmp(other, pred::IUGT, y, x);
        let s3 = m.select(other, o1, x, y);
        let s4 = m.select(other, o2, x, y);
        m.call(other, writes, vec![s3, s4]);
        m.optimise(FOLD | FACTS | DEAD);
        assert_eq!(stores(&m, then), [[x, y]]);
        assert_eq!(stores(&m, other), [[x, y]]);
        m.write();
    }

    #[test]
    fn licm_hoists_pure_invariants_splits_cond_entry_and_respects_traps() {
        // Part 1: conditional entry + nested invariant chain + safe vs unsafe div/rem + reads/lanes.
        let build = || {
            let mut k = kit();
            let i32t = k.m.int(32);
            let fty = k.m.func_ty(i32t, vec![i32t, i32t]);
            let inp = k.m.function("dx.op.loadInput.i32", fty, Some(Attr::ReadNone), false);
            let cb = k.m.function("dx.op.cbufferLoadLegacy.i32", fty, Some(Attr::ReadOnly), false);
            let wave = k.m.function("dx.op.waveReadLaneFirst.i32", fty, Some(Attr::NoUnwind), false);
            let (k0, k1, k3, k7, km1) = (
                k.m.i32(0),
                k.m.i32(1),
                k.m.i32(3),
                k.m.i32(7),
                k.m.i32(u32::MAX),
            );
            let n = k.m.call(k.b, inp, vec![k0, k0]);
            let a = k.m.call(k.b, inp, vec![k1, k0]);
            let d = k.m.call(k.b, inp, vec![k1, k1]); // potentially 0!
            let enter = k.m.cmp(k.b, pred::IUGT, n, k0);
            let (head, exit) = (k.m.new_block(), k.m.new_block());
            k.m.terminate(k.b, Term::CondBr(enter, head, exit));

            let idx = k.m.phi(head, i32t);
            let acc = k.m.phi(head, i32t);
            // Pure loop-invariant chain: must hoist into lazily split preheader.
            let inv1 = k.m.bin(head, Bin::Mul, a, k3);
            let inv2 = k.m.bin(head, Bin::Add, inv1, k7);
            let inv_div_safe = k.m.bin(head, Bin::UDiv, inv2, k3);
            let inv_cb = k.m.call(head, cb, vec![k0, k1]);
            // Negative controls: MUST NOT hoist!
            let unsafe_udiv = k.m.bin(head, Bin::UDiv, a, d);
            let unsafe_sdiv_m1 = k.m.bin(head, Bin::SDiv, a, km1);
            let mem_read = k.m.call(head, k.reads, vec![k0, k1]);
            let lane_op = k.m.call(head, wave, vec![a, k1]);
            // Combine everything into loop accumulator.
            let t0 = k.m.bin(head, Bin::Add, acc, inv_div_safe);
            let t1 = k.m.bin(head, Bin::Add, t0, inv_cb);
            let t2 = k.m.bin(head, Bin::Add, t1, mem_read);
            let t3 = k.m.bin(head, Bin::Add, t2, lane_op);
            let t4 = k.m.bin(head, Bin::Xor, t3, unsafe_udiv);
            let next_acc = k.m.bin(head, Bin::Xor, t4, unsafe_sdiv_m1);
            let next_idx = k.m.bin(head, Bin::Add, idx, k1);
            let more = k.m.cmp(head, pred::IULT, next_idx, n);
            k.m.terminate(head, Term::CondBr(more, head, exit));
            k.m.set_phi(idx, vec![(k0, k.b), (next_idx, head)]);
            k.m.set_phi(acc, vec![(k0, k.b), (next_acc, head)]);

            let final_acc = k.m.phi(exit, i32t);
            k.m.set_phi(final_acc, vec![(k0, k.b), (next_acc, head)]);
            k.m.call(exit, k.writes, vec![k0, final_acc]);
            k.m.terminate(exit, Term::Ret);
            (k.m, k.b, head, inv1, inv2, inv_div_safe, inv_cb, unsafe_udiv, unsafe_sdiv_m1, mem_read, lane_op)
        };

        let (mut m, entry, head, inv1, inv2, inv_div_safe, inv_cb, unsafe_udiv, unsafe_sdiv_m1, mem_read, lane_op) =
            build();
        m.optimise(LICM);
        // Edge `entry -> head` must have been split into a new preheader block.
        let Some(Term::CondBr(_, ph, _)) = m.blocks[entry].term else {
            panic!("entry should stay CondBr");
        };
        assert_ne!(ph, head, "conditional entry must split a dedicated preheader");
        assert!(matches!(m.blocks[ph].term, Some(Term::Br(h)) if h == head));
        let inst_id = |v: V| match v {
            V::Inst(i) => i,
            _ => unreachable!(),
        };
        // Invariant chain hoisted to `ph` in definition order!
        for v in [inv1, inv2, inv_div_safe, inv_cb] {
            assert!(m.blocks[ph].body.contains(&inst_id(v)), "{v:?} should be hoisted to preheader");
            assert!(!m.blocks[head].body.contains(&inst_id(v)), "{v:?} should leave loop header");
        }
        // Negative controls stayed inside `head`!
        for v in [unsafe_udiv, unsafe_sdiv_m1, mem_read, lane_op] {
            assert!(m.blocks[head].body.contains(&inst_id(v)), "{v:?} must NOT be hoisted");
            assert!(!m.blocks[ph].body.contains(&inst_id(v)), "{v:?} must NOT be in preheader");
        }
        // Header phis updated to reference `ph` instead of `entry`!
        for &p in &m.blocks[head].phis {
            let Op::Phi(inc) = &m.insts[p as usize].op else { panic!() };
            assert!(inc.iter().any(|&(_, from)| from == ph), "phi must name split preheader");
            assert!(!inc.iter().any(|&(_, from)| from == entry), "phi must not name stale entry");
        }
        m.write();

        // Part 2: nested loop hoists doubly-invariant expression out of BOTH loops.
        let mut k = kit();
        let i32t = k.m.int(32);
        let (k0, k1, k4) = (k.m.i32(0), k.m.i32(1), k.m.i32(4));
        let x = k.m.call(k.b, k.reads, vec![k0, k1]);
        let (outer, inner, outer_latch, exit) = (
            k.m.new_block(),
            k.m.new_block(),
            k.m.new_block(),
            k.m.new_block(),
        );
        k.m.terminate(k.b, Term::Br(outer));
        let oi = k.m.phi(outer, i32t);
        k.m.terminate(outer, Term::Br(inner));
        let ii = k.m.phi(inner, i32t);
        let dbl_inv = k.m.bin(inner, Bin::Add, x, k4);
        let use_it = k.m.bin(inner, Bin::Add, dbl_inv, ii);
        k.m.call(inner, k.writes, vec![ii, use_it]);
        let next_ii = k.m.bin(inner, Bin::Add, ii, k1);
        let in_more = k.m.cmp(inner, pred::IULT, next_ii, k4);
        k.m.terminate(inner, Term::CondBr(in_more, inner, outer_latch));
        k.m.set_phi(ii, vec![(k0, outer), (next_ii, inner)]);
        let next_oi = k.m.bin(outer_latch, Bin::Add, oi, k1);
        let out_more = k.m.cmp(outer_latch, pred::IULT, next_oi, k4);
        k.m.terminate(outer_latch, Term::CondBr(out_more, outer, exit));
        k.m.set_phi(oi, vec![(k0, k.b), (next_oi, outer_latch)]);
        k.m.terminate(exit, Term::Ret);
        k.m.optimise(LICM);
        assert!(
            k.m.blocks[k.b].body.contains(&inst_id(dbl_inv)),
            "doubly-invariant op must hoist all the way to entry"
        );
        assert!(!k.m.blocks[outer].body.contains(&inst_id(dbl_inv)));
        assert!(!k.m.blocks[inner].body.contains(&inst_id(dbl_inv)));
        k.m.write();
    }

    #[test]
    fn local_and_shared_memory_forwarding_non_aliasing_and_dse() {
        let mut k = kit();
        let (i32t, void) = (k.m.int(32), k.m.void());
        let arr = k.m.array(4, i32t);
        let priv_a = k.m.global("priv_a", arr, 0);
        let priv_b = k.m.global("priv_b", arr, 0);
        let lds = k.m.global("lds", arr, 3);
        let bty = k.m.func_ty(void, vec![i32t, i32t]);
        k.m.ptr(bty);
        let barrier = k.m.function("dx.op.barrier", bty, Some(Attr::NoDuplicate), false);
        let (k0, k1, k2, k9, k80) = (k.m.i32(0), k.m.i32(1), k.m.i32(2), k.m.i32(9), k.m.i32(80));
        let v1 = k.m.call(k.b, k.reads, vec![k0, k0]);
        let v2 = k.m.call(k.b, k.reads, vec![k1, k1]);
        let dyn_idx = k.m.call(k.b, k.reads, vec![k2, k2]);

        // 1) Dead overwritten store on priv_a[0] before any read, plus non-aliasing
        // forwarding across priv_b store, LDS store, UAV bufferStore, and dx.op.barrier!
        let pa0 = k.m.element(k.b, priv_a, k0);
        let pa1 = k.m.element(k.b, priv_a, k1);
        let pb0 = k.m.element(k.b, priv_b, k0);
        let lds0 = k.m.element(k.b, lds, k0);
        let lds1 = k.m.element(k.b, lds, k1);
        k.m.store(k.b, pa0, v1); // dead: overwritten below!
        k.m.store(k.b, pa1, v2);
        k.m.store(k.b, pa0, v2); // overwrites pa0 -> keeps this, drops first!
        k.m.store(k.b, pb0, v1); // unrelated private global
        k.m.store(k.b, lds0, v1); // unrelated LDS
        // Space-3 store -> load MUST NOT forward (wave-ordered LDS exchange);
        // space-3 load -> load DOES reuse across non-aliasing UAV bufferStore.
        let lds_after_st = k.m.load(k.b, lds0);
        k.m.call(k.b, k.writes, vec![v1, v2]); // unrelated UAV bufferStore
        let lds_reuse = k.m.load(k.b, lds0); // reuses lds_after_st across UAV store!
        // Barrier invalidates LDS, but MUST NOT invalidate priv_a!
        k.m.call(k.b, barrier, vec![k80, k9]);
        let pa0_after_bar = k.m.load(k.b, pa0); // forwards v2 across barrier!
        let lds0_after_bar = k.m.load(k.b, lds0); // MUST NOT reuse across barrier!
        // Dynamic-indexed store to priv_a invalidates priv_a[0] & priv_a[1],
        // but NOT priv_b[0]!
        let pa_dyn = k.m.element(k.b, priv_a, dyn_idx);
        k.m.store(k.b, pa_dyn, v1);
        let pa0_after_dyn = k.m.load(k.b, pa0); // MUST NOT forward (invalidated)!
        let pb0_after_dyn = k.m.load(k.b, pb0); // forwards v1 (different global)!
        // LDS dead overwritten store with non-aliasing const load lds1 in between:
        k.m.store(k.b, lds0, v1); // dead: overwritten after non-aliasing load lds1
        let lds1_read = k.m.load(k.b, lds1);
        k.m.store(k.b, lds0, v2);
        // Negative control: dynamic LDS load between two LDS stores preserves earlier store!
        let lds_dyn = k.m.element(k.b, lds, dyn_idx);
        k.m.store(k.b, lds1, v1);
        let lds_dyn_read = k.m.load(k.b, lds_dyn);
        k.m.store(k.b, lds1, v2);

        k.m.call(k.b, k.writes, vec![lds_after_st, lds_reuse]);
        k.m.call(k.b, k.writes, vec![pa0_after_bar, lds0_after_bar]);
        k.m.call(k.b, k.writes, vec![pa0_after_dyn, pb0_after_dyn]);
        k.m.call(k.b, k.writes, vec![lds1_read, lds_dyn_read]);
        k.m.terminate(k.b, Term::Ret);
        k.m.optimise(LOADS | DEAD);

        let st = stores(&k.m, k.b);
        // st[0] is the earlier UAV store (v1, v2)
        assert_eq!(
            st[1],
            [lds_after_st, lds_after_st],
            "lds0 store->load must not forward; second load reuses first across UAV store"
        );
        assert_eq!(st[2][0], v2, "pa0 forwarded across barrier");
        assert_eq!(st[2][1], lds0_after_bar, "lds0 NOT reused across barrier");
        assert_eq!(st[3][0], pa0_after_dyn, "pa0 NOT forwarded across dynamic store to priv_a");
        assert_eq!(st[3][1], v1, "pb0 forwarded across dynamic store to priv_a");

        // Count remaining Op::Store instructions on pa0, lds0, lds1.
        let count_stores_to = |ptr: V| -> usize {
            k.m.blocks[k.b]
                .body
                .iter()
                .filter(|&&id| matches!(k.m.insts[id as usize].op, Op::Store(p, _) if p == ptr))
                .count()
        };
        assert_eq!(count_stores_to(pa0), 1, "first dead store to pa0 eliminated");
        assert_eq!(count_stores_to(lds0), 2, "pre-barrier lds0 kept; dead post-barrier lds0 dropped");
        assert_eq!(count_stores_to(lds1), 2, "intervening dynamic lds load preserves both lds1 stores");
        k.m.write();
    }

    #[test]
    fn escaped_private_global_and_loop_header_do_not_misforward() {
        // Escaped global passed to a call disables private-global forwarding.
        let mut k = kit();
        let i32t = k.m.int(32);
        let arr = k.m.array(2, i32t);
        let p = k.m.global("esc", arr, 0);
        let ptr_ty = k.m.ptr(i32t);
        let cty = k.m.func_ty(i32t, vec![ptr_ty]);
        k.m.ptr(cty);
        let escape_fn = k.m.function("dx.op.unknownMutate", cty, Some(Attr::NoUnwind), false);
        let (k0, k1, k2) = (k.m.i32(0), k.m.i32(1), k.m.i32(2));
        let p0 = k.m.element(k.b, p, k0);
        k.m.store(k.b, p0, k1);
        k.m.call(k.b, escape_fn, vec![p0]);
        let after = k.m.load(k.b, p0);
        k.m.call(k.b, k.writes, vec![after, k2]);
        k.m.terminate(k.b, Term::Ret);
        k.m.optimise(LOADS | DEAD);
        assert_eq!(stores(&k.m, k.b), [[after, k2]], "escaped global must reload after call");
        k.m.write();

        // Loop header (2 preds) must NOT inherit preheader private global value across backedge!
        let mut k = kit();
        let i32t = k.m.int(32);
        let arr = k.m.array(2, i32t);
        let priv_g = k.m.global("loop_priv", arr, 0);
        let (k0, k1, k4) = (k.m.i32(0), k.m.i32(1), k.m.i32(4));
        let p0 = k.m.element(k.b, priv_g, k0);
        k.m.store(k.b, p0, k0);
        let (head, exit) = (k.m.new_block(), k.m.new_block());
        k.m.terminate(k.b, Term::Br(head));
        let idx = k.m.phi(head, i32t);
        let cur = k.m.load(head, p0); // changes every iteration!
        let inc = k.m.bin(head, Bin::Add, cur, k1);
        k.m.store(head, p0, inc);
        let next = k.m.bin(head, Bin::Add, idx, k1);
        let more = k.m.cmp(head, pred::IULT, next, k4);
        k.m.terminate(head, Term::CondBr(more, head, exit));
        k.m.set_phi(idx, vec![(k0, k.b), (next, head)]);
        let final_v = k.m.load(exit, p0);
        k.m.call(exit, k.writes, vec![final_v, k0]);
        k.m.terminate(exit, Term::Ret);
        k.m.optimise(ALL);
        assert!(
            k.m.blocks[head]
                .body
                .iter()
                .any(|&id| matches!(k.m.insts[id as usize].op, Op::Load(_))),
            "load inside loop header must NOT be forwarded from preheader"
        );
        k.m.write();
    }

    #[test]
    fn adjacent_redundant_barrier_elimination_and_negative_controls() {
        let mut k = kit();
        let (i32t, void) = (k.m.int(32), k.m.void());
        let bty = k.m.func_ty(void, vec![i32t, i32t]);
        k.m.ptr(bty);
        let barrier = k.m.function("dx.op.barrier", bty, Some(Attr::NoDuplicate), false);
        let arr = k.m.array(4, i32t);
        let lds = k.m.global("lds", arr, 3);
        let (k0, k1, k8, k9, k11, k80) = (
            k.m.i32(0),
            k.m.i32(1),
            k.m.i32(8),
            k.m.i32(9),
            k.m.i32(11),
            k.m.i32(80),
        );
        let x = k.m.call(k.b, k.reads, vec![k0, k1]);
        // 1) barrier(11) then pure arithmetic then barrier(9): 11 covers 9 -> drop second!
        k.m.call(k.b, barrier, vec![k80, k11]);
        let pure_sum = k.m.bin(k.b, Bin::Add, x, k1);
        k.m.call(k.b, barrier, vec![k80, k9]);
        // 2) LDS load resets adjacency -> next barrier(9) MUST stay!
        let p0 = k.m.element(k.b, lds, k0);
        let lv = k.m.load(k.b, p0);
        k.m.call(k.b, barrier, vec![k80, k9]);
        // 3) barrier(9) then barrier(11): 9 does NOT cover bit 2 -> keep barrier(11)!
        k.m.call(k.b, barrier, vec![k80, k11]);
        // 4) barrier(11) again immediately -> dropped!
        k.m.call(k.b, barrier, vec![k80, k11]);
        // 5) Negative control: fence-only (8) then sync-only (1) does NOT cover (9)!
        k.m.store(k.b, p0, pure_sum);
        k.m.call(k.b, barrier, vec![k80, k8]);
        k.m.call(k.b, barrier, vec![k80, k1]);
        k.m.call(k.b, barrier, vec![k80, k9]);
        k.m.call(k.b, k.writes, vec![lv, pure_sum]);
        let next = k.m.new_block();
        k.m.terminate(k.b, Term::Br(next));
        // 6) Barrier in a different block MUST stay even with no ops between!
        k.m.call(next, barrier, vec![k80, k9]);
        k.m.terminate(next, Term::Ret);

        k.m.optimise(BARRIERS);
        let barrier_modes = |b: usize| -> Vec<u64> {
            k.m.blocks[b]
                .body
                .iter()
                .filter_map(|&id| match &k.m.insts[id as usize].op {
                    Op::Call(f, args) if k.m.funcs[*f as usize].name == "dx.op.barrier" => {
                        k.m.int_k(args[1]).map(|(_, m)| m)
                    }
                    _ => None,
                })
                .collect()
        };
        assert_eq!(
            barrier_modes(k.b),
            vec![11, 9, 11, 8, 1, 9],
            "only strictly covered adjacent barriers should drop"
        );
        assert_eq!(barrier_modes(next), vec![9], "cross-block barrier must stay");
        k.m.write();
    }

    #[test]
    fn read_after_read_barrier_coalescing_and_soundness_negatives() {
        let trace_lds_ops = |m: &Module, b: usize| -> String {
            m.blocks[b]
                .body
                .iter()
                .filter_map(|&id| match &m.insts[id as usize].op {
                    Op::Call(f, _) if m.funcs[*f as usize].name == "dx.op.barrier" => Some('B'),
                    Op::Load(_) => Some('R'),
                    Op::Store(..) => Some('W'),
                    Op::AtomicRmw(..) | Op::CmpXchg(..) => Some('A'),
                    _ => None,
                })
                .collect()
        };

        // 1) Positive: `write -> read -> read -> overwrite -> read` cuts 5 -> 4 barriers
        //    under both `BARRIERS` and `ALL` (`BWBRBRBWBR` -> `BWBRRBWBR`).
        for passes in [BARRIERS, ALL] {
            let mut k = kit();
            let (i32t, void) = (k.m.int(32), k.m.void());
            let bty = k.m.func_ty(void, vec![i32t, i32t]);
            k.m.ptr(bty);
            let barrier = k.m.function("dx.op.barrier", bty, Some(Attr::NoDuplicate), false);
            let arr = k.m.array(8, i32t);
            let lds = k.m.global("lds", arr, 3);
            let (k0, k1, k9, k80) = (k.m.i32(0), k.m.i32(1), k.m.i32(9), k.m.i32(80));
            let v0 = k.m.call(k.b, k.reads, vec![k0, k1]);
            let p0 = k.m.element(k.b, lds, k0);
            let p1 = k.m.element(k.b, lds, k1);

            k.m.call(k.b, barrier, vec![k80, k9]);
            k.m.store(k.b, p0, v0);
            k.m.call(k.b, barrier, vec![k80, k9]);
            let r1 = k.m.load(k.b, p1);
            k.m.call(k.b, barrier, vec![k80, k9]);
            let r2 = k.m.load(k.b, p0);
            let next_v = k.m.bin(k.b, Bin::Add, r1, k1);
            k.m.call(k.b, barrier, vec![k80, k9]);
            k.m.store(k.b, p0, next_v);
            k.m.call(k.b, barrier, vec![k80, k9]);
            let r3 = k.m.load(k.b, p1);
            k.m.call(k.b, k.writes, vec![r1, r2]);
            k.m.call(k.b, k.writes, vec![r3, k0]);
            k.m.terminate(k.b, Term::Ret);

            assert_eq!(trace_lds_ops(&k.m, k.b), "BWBRBRBWBR");
            k.m.optimise(passes);
            assert_eq!(
                trace_lds_ops(&k.m, k.b),
                "BWBRRBWBR",
                "middle read-after-read barrier must drop while write barriers stay (passes={passes})"
            );
            k.m.write();
        }

        // 2) Positive: 3 consecutive reads separated by pure ALU, `ReadNone` call,
        //    and non-escaping `PrivateGlobal` load coalesce 5 -> 3 barriers (`BWBRRRBW`).
        {
            let mut k = kit();
            let (i32t, void) = (k.m.int(32), k.m.void());
            let bty = k.m.func_ty(void, vec![i32t, i32t]);
            k.m.ptr(bty);
            let barrier = k.m.function("dx.op.barrier", bty, Some(Attr::NoDuplicate), false);
            let arr = k.m.array(8, i32t);
            let lds = k.m.global("lds", arr, 3);
            let priv_g = k.m.global("priv_g", arr, 0);
            let (k0, k1, k2, k9, k80) = (
                k.m.i32(0),
                k.m.i32(1),
                k.m.i32(2),
                k.m.i32(9),
                k.m.i32(80),
            );
            let v0 = k.m.call(k.b, k.reads, vec![k0, k1]);
            let p0 = k.m.element(k.b, lds, k0);
            let p1 = k.m.element(k.b, lds, k1);
            let p2 = k.m.element(k.b, lds, k2);
            let priv0 = k.m.element(k.b, priv_g, k0);
            k.m.store(k.b, priv0, v0);

            k.m.call(k.b, barrier, vec![k80, k9]);
            k.m.store(k.b, p0, v0);
            k.m.call(k.b, barrier, vec![k80, k9]);
            let r1 = k.m.load(k.b, p0);
            let alu = k.m.bin(k.b, Bin::Xor, r1, k2);
            let pure_c = k.m.call(k.b, k.pure, vec![alu, k1]);
            let priv_ld = k.m.load(k.b, priv0);
            k.m.call(k.b, barrier, vec![k80, k9]);
            let r2 = k.m.load(k.b, p1);
            let alu2 = k.m.bin(k.b, Bin::Add, pure_c, priv_ld);
            k.m.call(k.b, barrier, vec![k80, k9]);
            let r3 = k.m.load(k.b, p2);
            let sum = k.m.bin(k.b, Bin::Add, r2, r3);
            let sum = k.m.bin(k.b, Bin::Add, sum, alu2);
            k.m.call(k.b, barrier, vec![k80, k9]);
            k.m.store(k.b, p0, sum);
            k.m.terminate(k.b, Term::Ret);

            k.m.optimise(BARRIERS);
            // Includes initial priv0 store ('W') and priv_ld ('R') between r1 and second barrier.
            assert_eq!(trace_lds_ops(&k.m, k.b), "WBWBRRRRBW");
            k.m.write();
        }

        // 3) Positive: end-of-shader `write -> read -> read -> bufferStore -> Ret`
        //    (no trailing LDS overwrite) drops the middle barrier (`3 -> 2`, `BWBRR`).
        {
            let mut k = kit();
            let (i32t, void) = (k.m.int(32), k.m.void());
            let bty = k.m.func_ty(void, vec![i32t, i32t]);
            k.m.ptr(bty);
            let barrier = k.m.function("dx.op.barrier", bty, Some(Attr::NoDuplicate), false);
            let arr = k.m.array(4, i32t);
            let lds = k.m.global("lds", arr, 3);
            let (k0, k1, k9, k80) = (k.m.i32(0), k.m.i32(1), k.m.i32(9), k.m.i32(80));
            let v0 = k.m.call(k.b, k.reads, vec![k0, k1]);
            let p0 = k.m.element(k.b, lds, k0);
            let p1 = k.m.element(k.b, lds, k1);

            k.m.call(k.b, barrier, vec![k80, k9]);
            k.m.store(k.b, p0, v0);
            k.m.call(k.b, barrier, vec![k80, k9]);
            let r1 = k.m.load(k.b, p0);
            k.m.call(k.b, barrier, vec![k80, k9]);
            let r2 = k.m.load(k.b, p1);
            k.m.call(k.b, k.writes, vec![r1, r2]);
            k.m.terminate(k.b, Term::Ret);

            assert_eq!(trace_lds_ops(&k.m, k.b), "BWBRBR");
            k.m.optimise(BARRIERS);
            assert_eq!(trace_lds_ops(&k.m, k.b), "BWBRR");
            k.m.write();
        }

        // 4) Negative: `write -> read -> write -> read` MUST keep all 4 barriers (`BWBRBWBR`).
        {
            let mut k = kit();
            let (i32t, void) = (k.m.int(32), k.m.void());
            let bty = k.m.func_ty(void, vec![i32t, i32t]);
            k.m.ptr(bty);
            let barrier = k.m.function("dx.op.barrier", bty, Some(Attr::NoDuplicate), false);
            let arr = k.m.array(4, i32t);
            let lds = k.m.global("lds", arr, 3);
            let (k0, k1, k9, k80) = (k.m.i32(0), k.m.i32(1), k.m.i32(9), k.m.i32(80));
            let v0 = k.m.call(k.b, k.reads, vec![k0, k1]);
            let p0 = k.m.element(k.b, lds, k0);
            let p1 = k.m.element(k.b, lds, k1);

            k.m.call(k.b, barrier, vec![k80, k9]);
            k.m.store(k.b, p0, v0);
            k.m.call(k.b, barrier, vec![k80, k9]);
            let r1 = k.m.load(k.b, p1);
            k.m.call(k.b, barrier, vec![k80, k9]);
            k.m.store(k.b, p0, r1);
            k.m.call(k.b, barrier, vec![k80, k9]);
            let r2 = k.m.load(k.b, p1);
            k.m.call(k.b, k.writes, vec![r1, r2]);
            k.m.terminate(k.b, Term::Ret);

            k.m.optimise(ALL);
            assert_eq!(trace_lds_ops(&k.m, k.b), "BWBRBWBR");
            k.m.write();
        }

        // 5) Negative: intervening LDS `AtomicRmw`, `CmpXchg`, UAV `atomicBinOp`,
        //    `bufferLoad`, `bufferStore`, or `waveReadLaneFirst` between reads MUST keep barriers.
        for kind in 0..6 {
            let mut k = kit();
            let (i32t, void) = (k.m.int(32), k.m.void());
            let bty = k.m.func_ty(void, vec![i32t, i32t]);
            k.m.ptr(bty);
            let barrier = k.m.function("dx.op.barrier", bty, Some(Attr::NoDuplicate), false);
            let fty_i32 = k.m.func_ty(i32t, vec![i32t, i32t]);
            k.m.ptr(fty_i32);
            let uav_atomic =
                k.m.function("dx.op.atomicBinOp.i32", fty_i32, Some(Attr::NoUnwind), false);
            let wave_op = k.m.function(
                "dx.op.waveReadLaneFirst.i32",
                fty_i32,
                Some(Attr::NoUnwind),
                false,
            );
            let arr = k.m.array(4, i32t);
            let lds = k.m.global("lds", arr, 3);
            let (k0, k1, k2, k9, k80) = (
                k.m.i32(0),
                k.m.i32(1),
                k.m.i32(2),
                k.m.i32(9),
                k.m.i32(80),
            );
            let v0 = k.m.call(k.b, k.reads, vec![k0, k1]);
            let p0 = k.m.element(k.b, lds, k0);
            let p1 = k.m.element(k.b, lds, k1);
            let p2 = k.m.element(k.b, lds, k2);

            k.m.call(k.b, barrier, vec![k80, k9]);
            k.m.store(k.b, p0, v0);
            k.m.call(k.b, barrier, vec![k80, k9]);
            let r1 = k.m.load(k.b, p1);
            let side = match kind {
                0 => k.m.atomic(k.b, crate::emit::bitcode::Rmw::Add, p2, k1),
                1 => k.m.cmpxchg(k.b, p2, k0, k1),
                2 => k.m.call(k.b, uav_atomic, vec![r1, k1]),
                3 => k.m.call(k.b, k.reads, vec![r1, k2]),
                4 => {
                    k.m.call(k.b, k.writes, vec![r1, k2]);
                    r1
                }
                _ => k.m.call(k.b, wave_op, vec![r1, k0]),
            };
            k.m.call(k.b, barrier, vec![k80, k9]);
            let r2 = k.m.load(k.b, p0);
            k.m.call(k.b, barrier, vec![k80, k9]);
            k.m.store(k.b, p0, side);
            k.m.call(k.b, k.writes, vec![r1, r2]);
            k.m.terminate(k.b, Term::Ret);

            let count_barriers = |m: &Module| -> usize {
                m.blocks[k.b]
                    .body
                    .iter()
                    .filter(|&&id| {
                        matches!(
                            &m.insts[id as usize].op,
                            Op::Call(f, _) if m.funcs[*f as usize].name == "dx.op.barrier"
                        )
                    })
                    .count()
            };
            assert_eq!(count_barriers(&k.m), 4);
            k.m.optimise(ALL);
            assert_eq!(
                count_barriers(&k.m),
                4,
                "intervening side-effect/lane op kind={kind} must preserve all 4 barriers"
            );
            k.m.write();
        }

        // 6) Negative: WAR hazard across a branch (`W1 -> B1(9) -> R1(lds[0]) -> B2(9) -> R2(lds[1]) -> CondBr`
        //    into `then` block storing `lds[0]` WITHOUT a barrier) MUST keep `B2(9)`!
        //    Also verifies cross-block reads (`Br`) and fence-only `barrier(8)` keep barriers.
        {
            let mut k = kit();
            let (i32t, void) = (k.m.int(32), k.m.void());
            let bty = k.m.func_ty(void, vec![i32t, i32t]);
            k.m.ptr(bty);
            let barrier = k.m.function("dx.op.barrier", bty, Some(Attr::NoDuplicate), false);
            let arr = k.m.array(4, i32t);
            let lds = k.m.global("lds", arr, 3);
            let (k0, k1, k8, k9, k80) = (
                k.m.i32(0),
                k.m.i32(1),
                k.m.i32(8),
                k.m.i32(9),
                k.m.i32(80),
            );
            let v0 = k.m.call(k.b, k.reads, vec![k0, k1]);
            let cond = k.m.cmp(k.b, pred::EQ, v0, k1);
            let p0 = k.m.element(k.b, lds, k0);
            let p1 = k.m.element(k.b, lds, k1);

            // Fence-only mode 8 without thread-group sync bit 1: must keep all three `barrier(8)`.
            k.m.call(k.b, barrier, vec![k80, k8]);
            let f1 = k.m.load(k.b, p0);
            k.m.call(k.b, barrier, vec![k80, k8]);
            let f2 = k.m.load(k.b, p1);
            k.m.call(k.b, barrier, vec![k80, k8]);

            // WAR across branch: B2 protects R1(p0) from the un-barriered store to p0 in `then_blk`!
            k.m.store(k.b, p0, v0);
            k.m.call(k.b, barrier, vec![k80, k9]);
            let r1 = k.m.load(k.b, p0);
            k.m.call(k.b, barrier, vec![k80, k9]);
            let r2 = k.m.load(k.b, p1);
            let (then_blk, exit_blk) = (k.m.new_block(), k.m.new_block());
            k.m.terminate(k.b, Term::CondBr(cond, then_blk, exit_blk));

            let sum = k.m.bin(then_blk, Bin::Add, r1, r2);
            k.m.store(then_blk, p0, sum);
            k.m.terminate(then_blk, Term::Br(exit_blk));

            let out_f = k.m.bin(exit_blk, Bin::Add, f1, f2);
            k.m.call(exit_blk, k.writes, vec![out_f, r2]);
            k.m.terminate(exit_blk, Term::Ret);

            k.m.optimise(ALL);
            assert_eq!(
                trace_lds_ops(&k.m, k.b),
                "BRBRBWBRBR",
                "fence-only barriers and branch-exiting WAR barrier must stay intact"
            );
            k.m.write();
        }
    }

    #[test]
    fn ptr_path_aliasing_scalar_aggregate_signed_multidim_and_deep_gep() {
        // 1a-i: Scalar global `V::Global(g)` vs `gep ty, g, 0` MUST canonicalize to the same slot.
        {
            let mut k = kit();
            let i32t = k.m.int(32);
            let ptr_i32 = k.m.ptr(i32t);
            let g = k.m.global("scalar_g", i32t, 0);
            let (k0, k1, k2) = (k.m.i32(0), k.m.i32(1), k.m.i32(2));
            let v1 = k.m.call(k.b, k.reads, vec![k0, k0]);
            let v2 = k.m.call(k.b, k.reads, vec![k1, k1]);
            let g_gep0 = k.m.push(k.b, ptr_i32, Op::Gep(i32t, g, vec![k0]));
            k.m.store(k.b, g, v1);
            let read_via_gep = k.m.load(k.b, g_gep0); // must see v1!
            k.m.store(k.b, g_gep0, v2);
            let read_via_global = k.m.load(k.b, g); // must see v2, NOT stale v1!
            k.m.call(k.b, k.writes, vec![read_via_gep, read_via_global]);
            k.m.terminate(k.b, Term::Ret);
            k.m.optimise(LOADS | DEAD);
            assert_eq!(
                stores(&k.m, k.b),
                [[v1, v2]],
                "scalar V::Global(g) and gep(i32, g, 0) must share canonical slot"
            );
            // Also verify `Store(g, v1)` is NOT unsafely deleted when `Load(gep(g,0))`
            // cannot be forwarded (e.g., after an unknown read or with SharedGlobal).
            let mut k2m = kit();
            let i32t = k2m.m.int(32);
            let ptr_lds = k2m.m.ptr_in(i32t, 3);
            let sg = k2m.m.global("scalar_lds", i32t, 3);
            let (z0, z1) = (k2m.m.i32(0), k2m.m.i32(1));
            let a = k2m.m.call(k2m.b, k2m.reads, vec![z0, z0]);
            let b = k2m.m.call(k2m.b, k2m.reads, vec![z1, z1]);
            let sg_gep0 = k2m.m.push(k2m.b, ptr_lds, Op::Gep(i32t, sg, vec![z0]));
            k2m.m.store(k2m.b, sg, a);
            k2m.m.store(k2m.b, sg_gep0, b);
            let out = k2m.m.load(k2m.b, sg);
            let out_reuse = k2m.m.load(k2m.b, sg_gep0);
            k2m.m.call(k2m.b, k2m.writes, vec![out, out_reuse]);
            k2m.m.terminate(k2m.b, Term::Ret);
            k2m.m.optimise(LOADS | DEAD);
            assert_eq!(
                stores(&k2m.m, k2m.b),
                [[out, out]],
                "LDS scalar store->load must not forward; second load reuses canonical alias"
            );
            let rem_stores = k2m.m.blocks[k2m.b]
                .body
                .iter()
                .filter(|&&id| matches!(k2m.m.insts[id as usize].op, Op::Store(..)))
                .count();
            assert_eq!(rem_stores, 1, "overwritten store via equivalent scalar GEP drops first");
            let _ = k2;
        }

        // 1a-iii: Wave-ordered LDS exchange (`lds[bucket] = lane; if (lds[bucket] == lane)`)
        // must never forward space-3 stores into subsequent loads (neither const nor dynamic),
        // while consecutive loads still reuse the first load.
        {
            let mut k = kit();
            let i32t = k.m.int(32);
            let arr = k.m.array(64, i32t);
            let lds = k.m.global("lds_wave_exch", arr, 3);
            let (k0, k1) = (k.m.i32(0), k.m.i32(1));
            let bucket = k.m.call(k.b, k.reads, vec![k0, k0]);
            let lane = k.m.call(k.b, k.reads, vec![k1, k1]);
            let p_dyn = k.m.element(k.b, lds, bucket);
            let p_c0 = k.m.element(k.b, lds, k0);
            k.m.store(k.b, p_dyn, lane);
            let rd_dyn_1 = k.m.load(k.b, p_dyn);
            let rd_dyn_2 = k.m.load(k.b, p_dyn);
            k.m.store(k.b, p_c0, lane);
            let rd_c0_1 = k.m.load(k.b, p_c0);
            let rd_c0_2 = k.m.load(k.b, p_c0);
            k.m.call(k.b, k.writes, vec![rd_dyn_1, rd_dyn_2]);
            k.m.call(k.b, k.writes, vec![rd_c0_1, rd_c0_2]);
            k.m.terminate(k.b, Term::Ret);
            k.m.optimise(LOADS | DEAD);
            assert_eq!(
                stores(&k.m, k.b),
                [[rd_dyn_1, rd_dyn_1], [rd_c0_1, rd_c0_1]],
                "space-3 store->load must never forward (const or dynamic), while load->load reuses"
            );
        }

        // 1a-ii: Whole-aggregate store/load vs field access MUST invalidate each other.
        {
            let mut k = kit();
            let i32t = k.m.int(32);
            let st_ty = k.m.named_struct("pair", vec![i32t, i32t]);
            let ptr_i32 = k.m.ptr(i32t);
            let g = k.m.global("agg_g", st_ty, 0);
            let (k0, k1) = (k.m.i32(0), k.m.i32(1));
            let v1 = k.m.call(k.b, k.reads, vec![k0, k0]);
            let v2 = k.m.call(k.b, k.reads, vec![k1, k1]);
            let agg_k = k.m.aggregate(st_ty, &[k1, k1]);
            let f0 = k.m.push(k.b, ptr_i32, Op::Gep(st_ty, g, vec![k0, k0]));
            // Store field -> whole-aggregate load -> overwrite field: first field store MUST stay!
            k.m.store(k.b, f0, v1);
            let whole = k.m.load(k.b, g);
            let whole_f0 = k.m.extract(k.b, whole, 0);
            k.m.store(k.b, f0, v2);
            // Whole-aggregate store invalidates cached field value -> next field load MUST reload!
            k.m.store(k.b, g, agg_k);
            let f0_after_agg = k.m.load(k.b, f0);
            k.m.call(k.b, k.writes, vec![whole_f0, f0_after_agg]);
            k.m.terminate(k.b, Term::Ret);
            k.m.optimise(LOADS | DEAD);
            assert_eq!(
                stores(&k.m, k.b),
                [[whole_f0, f0_after_agg]],
                "whole-aggregate store must invalidate field load (no stale v2)"
            );
            let f0_stores = k.m.blocks[k.b]
                .body
                .iter()
                .filter(|&&id| matches!(k.m.insts[id as usize].op, Op::Store(p, _) if p == f0))
                .count();
            assert_eq!(f0_stores, 2, "whole-aggregate load must preserve preceding field store");
        }

        // 1b: Signed negative GEP index (`gep i32, (gep [4 x i32], g, 0, 1), -1` == `[0]`,
        //     and OOB `gep i32, (gep [4 x i32], g, 0, 0), -1` falls back to Dynamic).
        {
            let mut k = kit();
            let i32t = k.m.int(32);
            let ptr_i32 = k.m.ptr(i32t);
            let arr = k.m.array(4, i32t);
            let g = k.m.global("signed_g", arr, 0);
            let (k0, k1, km1) = (k.m.i32(0), k.m.i32(1), k.m.i32(u32::MAX));
            let v1 = k.m.call(k.b, k.reads, vec![k0, k0]);
            let v2 = k.m.call(k.b, k.reads, vec![k1, k1]);
            let p0 = k.m.element(k.b, g, k0);
            let p1 = k.m.element(k.b, g, k1);
            let p1_m1 = k.m.push(k.b, ptr_i32, Op::Gep(i32t, p1, vec![km1]));
            let p0_m1 = k.m.push(k.b, ptr_i32, Op::Gep(i32t, p0, vec![km1]));

            // In-bounds negative step `1 + (-1) == 0` aliases `p0`: must forward `v2`!
            k.m.store(k.b, p0, v1);
            k.m.store(k.b, p1_m1, v2);
            let after_inbounds = k.m.load(k.b, p0);

            // OOB negative step `0 + (-1) == -1` falls back to Dynamic:
            // Load must prevent DSE of `p0`, and Store must invalidate `p0`!
            k.m.store(k.b, p0, v1);
            let oob_rd = k.m.load(k.b, p0_m1);
            k.m.store(k.b, p0, v2);
            k.m.store(k.b, p0_m1, v1);
            let after_oob_st = k.m.load(k.b, p0);

            k.m.call(k.b, k.writes, vec![after_inbounds, oob_rd]);
            k.m.call(k.b, k.writes, vec![after_oob_st, k0]);
            k.m.terminate(k.b, Term::Ret);
            k.m.optimise(LOADS | DEAD);
            let st = stores(&k.m, k.b);
            assert_eq!(st[0][0], v2, "gep(p1, -1) must alias p0 and forward v2");
            assert_eq!(st[1][0], after_oob_st, "OOB negative GEP store must invalidate p0");
            let p0_stores = k.m.blocks[k.b]
                .body
                .iter()
                .filter(|&&id| matches!(k.m.insts[id as usize].op, Op::Store(p, _) if p == p0))
                .count();
            assert_eq!(p0_stores, 2, "OOB negative GEP load must preserve earlier p0 store");
        }

        // 1c: Multi-dimensional array flattening `gep i32, (gep [2 x [2 x i32]], g, 0, 0, 1), 1`
        //     aliases `gep g, 0, 1, 0` -> must fall back to Dynamic (no stale forward, no DSE).
        {
            let mut k = kit();
            let i32t = k.m.int(32);
            let ptr_i32 = k.m.ptr(i32t);
            let inner = k.m.array(2, i32t);
            let outer = k.m.array(2, inner);
            let g = k.m.global("md_g", outer, 0);
            let (k0, k1) = (k.m.i32(0), k.m.i32(1));
            let v1 = k.m.call(k.b, k.reads, vec![k0, k0]);
            let v2 = k.m.call(k.b, k.reads, vec![k1, k1]);
            let p10 = k.m.push(k.b, ptr_i32, Op::Gep(outer, g, vec![k0, k1, k0]));
            let p01 = k.m.push(k.b, ptr_i32, Op::Gep(outer, g, vec![k0, k0, k1]));
            let p01_flat = k.m.push(k.b, ptr_i32, Op::Gep(i32t, p01, vec![k1]));

            k.m.store(k.b, p10, v1);
            let rd_flat = k.m.load(k.b, p01_flat); // reads [1, 0] via flattened GEP!
            k.m.store(k.b, p10, v2);
            k.m.store(k.b, p01_flat, v1); // overwrites [1, 0] via flattened GEP!
            let rd_p10 = k.m.load(k.b, p10); // MUST NOT forward stale v2!

            k.m.call(k.b, k.writes, vec![rd_flat, rd_p10]);
            k.m.terminate(k.b, Term::Ret);
            k.m.optimise(LOADS | DEAD);
            assert_eq!(
                stores(&k.m, k.b),
                [[rd_flat, rd_p10]],
                "flattened multi-dim GEP store must invalidate [1, 0]"
            );
            let p10_stores = k.m.blocks[k.b]
                .body
                .iter()
                .filter(|&&id| matches!(k.m.insts[id as usize].op, Op::Store(p, _) if p == p10))
                .count();
            assert_eq!(
                p10_stores, 2,
                "flattened multi-dim GEP load must prevent DSE of [1, 0] store"
            );
        }

        // 1d: Deep GEP chains (>32 hops) MUST agree with `escaped_globals` and invalidate `g`.
        {
            let mut k = kit();
            let i32t = k.m.int(32);
            let ptr_i32 = k.m.ptr(i32t);
            let arr = k.m.array(4, i32t);
            let g = k.m.global("deep_g", arr, 0);
            let (k0, k1, k2) = (k.m.i32(0), k.m.i32(1), k.m.i32(2));
            let v1 = k.m.call(k.b, k.reads, vec![k0, k0]);
            let v2 = k.m.call(k.b, k.reads, vec![k1, k1]);
            let dyn_idx = k.m.call(k.b, k.reads, vec![k2, k2]);
            let p0 = k.m.element(k.b, g, k0);
            let mut p_deep_const = p0;
            let mut p_deep_dyn = k.m.element(k.b, g, dyn_idx);
            for _ in 0..35 {
                p_deep_const = k.m.push(k.b, ptr_i32, Op::Gep(i32t, p_deep_const, vec![k0]));
                p_deep_dyn = k.m.push(k.b, ptr_i32, Op::Gep(i32t, p_deep_dyn, vec![k0]));
            }

            // 36-hop const chain aliases p0 -> forwards v2 (not stale v1).
            k.m.store(k.b, p0, v1);
            k.m.store(k.b, p_deep_const, v2);
            let after_deep_const = k.m.load(k.b, p0);

            // 36-hop dynamic chain must invalidate p0 on Store, Load (prevent DSE), and AtomicRmw.
            k.m.store(k.b, p0, v1);
            let deep_rd = k.m.load(k.b, p_deep_dyn);
            k.m.store(k.b, p0, v2);
            k.m.store(k.b, p_deep_dyn, v1);
            let after_deep_st = k.m.load(k.b, p0);
            k.m.store(k.b, p0, v2);
            let deep_rmw = k.m.atomic(k.b, crate::emit::bitcode::Rmw::Add, p_deep_dyn, k1);
            let after_deep_rmw = k.m.load(k.b, p0);

            k.m.call(k.b, k.writes, vec![after_deep_const, deep_rd]);
            k.m.call(k.b, k.writes, vec![after_deep_st, deep_rmw]);
            k.m.call(k.b, k.writes, vec![after_deep_rmw, k0]);
            k.m.terminate(k.b, Term::Ret);
            k.m.optimise(LOADS | DEAD);
            let st = stores(&k.m, k.b);
            assert_eq!(st[0][0], v2, "36-hop constant GEP must alias p0");
            assert_eq!(st[1][0], after_deep_st, "36-hop dynamic GEP store must invalidate p0");
            assert_eq!(st[2][0], after_deep_rmw, "36-hop dynamic GEP atomic must invalidate p0");
            let p0_stores = k.m.blocks[k.b]
                .body
                .iter()
                .filter(|&&id| matches!(k.m.insts[id as usize].op, Op::Store(p, _) if p == p0))
                .count();
            assert_eq!(
                p0_stores, 3,
                "36-hop dynamic load/store/atomic must preserve all 3 live p0 stores"
            );
        }
    }

    #[test]
    fn licm_negative_controls_speculative_resources_uniformity_discard_and_signed_const_gep() {
        let inst_id = |v: V| match v {
            V::Inst(i) => i,
            _ => panic!("expected V::Inst, got {v:?}"),
        };

        // 2a: Conditional `if (valid)` inside loop MUST NOT speculatively hoist
        //     createHandleFromHeap (even with nonUniform=true or const idx),
        //     annotateHandle, cbufferLoadLegacy, or getDimensions, while pure
        //     math (`unary.f32`) in the same conditional block still hoists.
        {
            let mut k = kit();
            let (i32t, i1t, f32t) = (k.m.int(32), k.m.int(1), k.m.float());
            let hty = k.m.func_ty(i32t, vec![i32t, i32t, i1t, i1t]);
            let aty = k.m.func_ty(i32t, vec![i32t, i32t, i32t]);
            let fty = k.m.func_ty(i32t, vec![i32t, i32t]);
            let uty = k.m.func_ty(f32t, vec![i32t, f32t]);
            let heap =
                k.m.function("dx.op.createHandleFromHeap", hty, Some(Attr::ReadNone), false);
            let ann = k.m.function("dx.op.annotateHandle", aty, Some(Attr::ReadNone), false);
            let cb = k.m.function("dx.op.cbufferLoadLegacy.i32", fty, Some(Attr::ReadOnly), false);
            let dims = k.m.function("dx.op.getDimensions", fty, Some(Attr::ReadOnly), false);
            let unary = k.m.function("dx.op.unary.f32", uty, Some(Attr::ReadNone), false);
            let (k0, k1, k4, k13, k59, k72, k216, k218) = (
                k.m.i32(0),
                k.m.i32(1),
                k.m.i32(4),
                k.m.i32(13),
                k.m.i32(59),
                k.m.i32(72),
                k.m.i32(216),
                k.m.i32(218),
            );
            let (yes, no) = (k.m.bool(true), k.m.bool(false));
            let slot = k.m.call(k.b, k.reads, vec![k0, k0]);
            let cond_val = k.m.call(k.b, k.reads, vec![k1, k0]);
            let xf = k.m.cast(k.b, Cast::Bitcast, slot, f32t);

            let (head, guarded, latch, exit) = (
                k.m.new_block(),
                k.m.new_block(),
                k.m.new_block(),
                k.m.new_block(),
            );
            k.m.terminate(k.b, Term::Br(head));
            let idx = k.m.phi(head, i32t);
            let has_valid = k.m.cmp(head, pred::NE, cond_val, k0);
            k.m.terminate(head, Term::CondBr(has_valid, guarded, latch));

            let h_dyn_nu = k.m.call(guarded, heap, vec![k218, slot, no, yes]);
            let h_const = k.m.call(guarded, heap, vec![k218, k0, no, no]);
            let h_ann = k.m.call(guarded, ann, vec![k216, h_dyn_nu, k0]);
            let cb_v = k.m.call(guarded, cb, vec![k59, h_ann]);
            let dim_v = k.m.call(guarded, dims, vec![k72, h_const]);
            let pure_sin = k.m.call(guarded, unary, vec![k13, xf]);
            let sin_i = k.m.cast(guarded, Cast::Bitcast, pure_sin, i32t);
            let sum = k.m.bin(guarded, Bin::Add, cb_v, dim_v);
            let sum2 = k.m.bin(guarded, Bin::Add, sum, sin_i);
            k.m.call(guarded, k.writes, vec![idx, sum2]);
            k.m.terminate(guarded, Term::Br(latch));

            let next = k.m.bin(latch, Bin::Add, idx, k1);
            let more = k.m.cmp(latch, pred::IULT, next, k4);
            k.m.terminate(latch, Term::CondBr(more, head, exit));
            k.m.set_phi(idx, vec![(k0, k.b), (next, latch)]);
            k.m.terminate(exit, Term::Ret);

            k.m.optimise(LICM);
            for v in [h_dyn_nu, h_const, h_ann, cb_v, dim_v] {
                assert!(
                    k.m.blocks[guarded].body.contains(&inst_id(v)),
                    "guarded resource/query call {v:?} MUST NOT hoist speculatively"
                );
                assert!(!k.m.blocks[k.b].body.contains(&inst_id(v)));
            }
            assert!(
                k.m.blocks[k.b].body.contains(&inst_id(pure_sin)),
                "pure math unary.f32 in guarded block is safe to hoist"
            );
            k.m.write();
        }

        // 2b-i: `header: condbr %c, body, header; body: ... condbr %done, exit, header`
        //       (`body` dominates all `exits` yet is NOT guaranteed on iter 0):
        //       MUST NOT hoist uniform `createHandleFromHeap`, `cbufferLoadLegacy`, or
        //       dynamic `Op::Load(ConstGlobal)` from `body`.
        {
            let mut k = kit();
            let (i32t, i1t) = (k.m.int(32), k.m.int(1));
            let arr4 = k.m.array(4, i32t);
            let c_init = k.m.undef(arr4);
            let cg = k.m.constant_global("tbl", c_init);
            let hty = k.m.func_ty(i32t, vec![i32t, i32t, i1t, i1t]);
            let fty = k.m.func_ty(i32t, vec![i32t, i32t]);
            let heap =
                k.m.function("dx.op.createHandleFromHeap", hty, Some(Attr::ReadNone), false);
            let cb = k.m.function("dx.op.cbufferLoadLegacy.i32", fty, Some(Attr::ReadOnly), false);
            let (k0, k1, k4, k59, k218) = (
                k.m.i32(0),
                k.m.i32(1),
                k.m.i32(4),
                k.m.i32(59),
                k.m.i32(218),
            );
            let no = k.m.bool(false);
            let dyn_idx = k.m.call(k.b, k.reads, vec![k0, k0]);
            let ptr_dyn = k.m.element(k.b, cg, dyn_idx);

            let (head, body, exit) = (k.m.new_block(), k.m.new_block(), k.m.new_block());
            k.m.terminate(k.b, Term::Br(head));
            let iter = k.m.phi(head, i32t);
            let next_h = k.m.bin(head, Bin::Add, iter, k1);
            let ready = k.m.cmp(head, pred::EQ, iter, dyn_idx);
            k.m.terminate(head, Term::CondBr(ready, body, head));

            let h_unif = k.m.call(body, heap, vec![k218, dyn_idx, no, no]);
            let cb_v = k.m.call(body, cb, vec![k59, h_unif]);
            let dyn_cg_load = k.m.load(body, ptr_dyn);
            let sum = k.m.bin(body, Bin::Add, cb_v, dyn_cg_load);
            k.m.call(body, k.writes, vec![iter, sum]);
            let done = k.m.cmp(body, pred::IUGE, next_h, k4);
            k.m.terminate(body, Term::CondBr(done, exit, head));
            k.m.set_phi(iter, vec![(k0, k.b), (next_h, head), (next_h, body)]);
            k.m.terminate(exit, Term::Ret);

            k.m.optimise(LICM);
            for v in [h_unif, cb_v, dyn_cg_load] {
                assert!(
                    k.m.blocks[body].body.contains(&inst_id(v)),
                    "{v:?} in continue-skipped exit-dominating body MUST NOT hoist"
                );
                assert!(!k.m.blocks[k.b].body.contains(&inst_id(v)));
            }
            k.m.write();
        }

        // 2b-ii: `dx.op.discard` inside `header` stops `guaranteed` for subsequent ops
        //        in `header` and any `Term::Br` successor block, while ops BEFORE `discard`
        //        and clean `header -> Br(b1)` chains without `discard` DO hoist.
        {
            let mut k = kit();
            let (i32t, i1t, void) = (k.m.int(32), k.m.int(1), k.m.void());
            let dty = k.m.func_ty(void, vec![i32t, i1t]);
            let fty = k.m.func_ty(i32t, vec![i32t, i32t]);
            k.m.ptr(dty);
            let discard = k.m.function("dx.op.discard", dty, Some(Attr::NoUnwind), false);
            let cb = k.m.function("dx.op.cbufferLoadLegacy.i32", fty, Some(Attr::ReadOnly), false);
            let arr4 = k.m.array(4, i32t);
            let c_init = k.m.undef(arr4);
            let cg = k.m.constant_global("tbl_d", c_init);
            let (k0, k1, k4, k59, k82) = (
                k.m.i32(0),
                k.m.i32(1),
                k.m.i32(4),
                k.m.i32(59),
                k.m.i32(82),
            );
            let dyn_idx = k.m.call(k.b, k.reads, vec![k0, k0]);
            let bad = k.m.cmp(k.b, pred::IUGE, dyn_idx, k4);
            let ptr_dyn = k.m.element(k.b, cg, dyn_idx);

            let (head, b1, exit) = (k.m.new_block(), k.m.new_block(), k.m.new_block());
            k.m.terminate(k.b, Term::Br(head));
            let iter = k.m.phi(head, i32t);
            let cb_before = k.m.call(head, cb, vec![k59, k0]);
            k.m.call(head, discard, vec![k82, bad]);
            let cb_after = k.m.call(head, cb, vec![k59, k1]);
            let load_after = k.m.load(head, ptr_dyn);
            k.m.terminate(head, Term::Br(b1));

            let cb_in_b1 = k.m.call(b1, cb, vec![k59, k4]);
            let s0 = k.m.bin(b1, Bin::Add, cb_before, cb_after);
            let s1 = k.m.bin(b1, Bin::Add, s0, load_after);
            let s2 = k.m.bin(b1, Bin::Add, s1, cb_in_b1);
            k.m.call(b1, k.writes, vec![iter, s2]);
            let next = k.m.bin(b1, Bin::Add, iter, k1);
            let more = k.m.cmp(b1, pred::IULT, next, k4);
            k.m.terminate(b1, Term::CondBr(more, head, exit));
            k.m.set_phi(iter, vec![(k0, k.b), (next, b1)]);
            k.m.terminate(exit, Term::Ret);

            k.m.optimise(LICM);
            assert!(
                k.m.blocks[k.b].body.contains(&inst_id(cb_before)),
                "cbufferLoadLegacy BEFORE discard in header must hoist"
            );
            assert!(
                k.m.blocks[head].body.contains(&inst_id(cb_after)),
                "cbufferLoadLegacy AFTER discard in header must NOT hoist"
            );
            assert!(
                k.m.blocks[head].body.contains(&inst_id(load_after)),
                "dynamic ConstGlobal load AFTER discard in header must NOT hoist"
            );
            assert!(
                k.m.blocks[b1].body.contains(&inst_id(cb_in_b1)),
                "cbufferLoadLegacy in block after discard must NOT hoist"
            );
            k.m.write();
        }

        // Positive control for 2b: clean `header -> Br(b1)` without `discard` DOES hoist from `b1`.
        {
            let mut k = kit();
            let i32t = k.m.int(32);
            let fty = k.m.func_ty(i32t, vec![i32t, i32t]);
            let cb = k.m.function("dx.op.cbufferLoadLegacy.i32", fty, Some(Attr::ReadOnly), false);
            let (k0, k1, k4, k59) = (k.m.i32(0), k.m.i32(1), k.m.i32(4), k.m.i32(59));
            let (head, b1, exit) = (k.m.new_block(), k.m.new_block(), k.m.new_block());
            k.m.terminate(k.b, Term::Br(head));
            let iter = k.m.phi(head, i32t);
            k.m.terminate(head, Term::Br(b1));
            let cb_b1 = k.m.call(b1, cb, vec![k59, k0]);
            k.m.call(b1, k.writes, vec![iter, cb_b1]);
            let next = k.m.bin(b1, Bin::Add, iter, k1);
            let more = k.m.cmp(b1, pred::IULT, next, k4);
            k.m.terminate(b1, Term::CondBr(more, head, exit));
            k.m.set_phi(iter, vec![(k0, k.b), (next, b1)]);
            k.m.terminate(exit, Term::Ret);
            k.m.optimise(LICM);
            assert!(
                k.m.blocks[k.b].body.contains(&inst_id(cb_b1)),
                "unconditional single-pred Br chain from header with no discard must hoist"
            );
            k.m.write();
        }

        // 2c: `is_in_bounds_const_global_ptr` rejects signed `i8(-1)` into `[512 x i32]`
        //     and rejects mismatched GEP `arr_ty`, while allowing provably in-bounds `i32(7)`.
        {
            let mut k = kit();
            let i32t = k.m.int(32);
            let ptr_i32 = k.m.ptr(i32t);
            let arr512 = k.m.array(512, i32t);
            let arr4 = k.m.array(4, i32t);
            let c_init = k.m.undef(arr512);
            let cg = k.m.constant_global("big_tbl", c_init);
            let (k0, k1, k4, k7, km1_i8) = (
                k.m.i32(0),
                k.m.i32(1),
                k.m.i32(4),
                k.m.i32(7),
                k.m.i8(u8::MAX),
            );
            let flag = k.m.call(k.b, k.reads, vec![k0, k0]);
            let p_neg_i8 = k.m.push(k.b, ptr_i32, Op::Gep(arr512, cg, vec![k0, km1_i8]));
            let p_mismatch = k.m.push(k.b, ptr_i32, Op::Gep(arr4, cg, vec![k0, k1]));
            let p_ok = k.m.push(k.b, ptr_i32, Op::Gep(arr512, cg, vec![k0, k7]));

            let (head, guarded, latch, exit) = (
                k.m.new_block(),
                k.m.new_block(),
                k.m.new_block(),
                k.m.new_block(),
            );
            k.m.terminate(k.b, Term::Br(head));
            let iter = k.m.phi(head, i32t);
            let cond = k.m.cmp(head, pred::NE, flag, k0);
            k.m.terminate(head, Term::CondBr(cond, guarded, latch));

            let ld_neg = k.m.load(guarded, p_neg_i8);
            let ld_mis = k.m.load(guarded, p_mismatch);
            let ld_ok = k.m.load(guarded, p_ok);
            let s0 = k.m.bin(guarded, Bin::Add, ld_neg, ld_mis);
            let s1 = k.m.bin(guarded, Bin::Add, s0, ld_ok);
            k.m.call(guarded, k.writes, vec![iter, s1]);
            k.m.terminate(guarded, Term::Br(latch));

            let next = k.m.bin(latch, Bin::Add, iter, k1);
            let more = k.m.cmp(latch, pred::IULT, next, k4);
            k.m.terminate(latch, Term::CondBr(more, head, exit));
            k.m.set_phi(iter, vec![(k0, k.b), (next, latch)]);
            k.m.terminate(exit, Term::Ret);

            k.m.optimise(LICM);
            assert!(
                k.m.blocks[guarded].body.contains(&inst_id(ld_neg)),
                "i8(-1) ConstGlobal GEP is OOB and MUST NOT hoist speculatively"
            );
            assert!(
                k.m.blocks[guarded].body.contains(&inst_id(ld_mis)),
                "mismatched arr_ty ConstGlobal GEP MUST NOT hoist speculatively"
            );
            assert!(
                k.m.blocks[k.b].body.contains(&inst_id(ld_ok)),
                "provably in-bounds ConstGlobal GEP load must hoist"
            );
            k.m.write();
        }
    }

    // ---- dxil.dll validation, hardware GPU parity & GPU timestamps ----

    #[cfg(windows)]
    mod hw_tests {
        use super::*;
        use crate::emit::host::{Dispatch, Host, Root, View};
        use crate::emit::shader::Shader;
        use crate::emit::{HostShader, lower, validator, with_shader_opt};
        use crate::native::{
            ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo,
            UsedResource,
        };
        use crate::{io, ir, resource, structure};

        fn hw_host() -> Option<Host> {
            match Host::new(false) {
                Ok(h) => Some(h),
                Err(e) => {
                    if std::env::var("VICTORY_REQUIRE_HW_GPU").is_ok_and(|v| v == "1") {
                        panic!("VICTORY_REQUIRE_HW_GPU=1 but no SM 6.6 hardware GPU: {e}");
                    }
                    eprintln!("no SM 6.6 hardware device; skipped ({e})");
                    None
                }
            }
        }

        fn validate_dxil(dxil: &[u8]) {
            if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
                let mut copy = dxil.to_vec();
                let ours = copy[4..20].to_vec();
                v.validate(&mut copy).expect("dxil.dll validation failed");
                assert_eq!(copy[4..20], ours[..], "DXIL container hash mismatch");
            }
        }

        /// Builds a realistic SM 6.6 compute shader with a conditional-entry loop
        /// containing loop-invariant CBV loads, heap handle creation, transcendental +
        /// algebraic/shift/div-by-pow2/select/zext chains, a dynamic-divisor negative
        /// control, and IEEE-754 NaN compare negation.
        fn build_loop_licm_fold_cs(
            passes: u32,
            iters: u32,
        ) -> (HostShader, usize, usize, std::time::Duration) {
            let t0 = std::time::Instant::now();
            let (dxil, inst_count, loop_insts) = with_shader_opt(passes, || {
                let mut s = Shader::new(false);
                s.threads = Some([64, 1, 1]);
                s.user_data = 4;
                let ud = s.user_data_handle();
                let (e, i32t, f32t) = (s.entry, s.t.i32, s.t.f32);
                let (k0, k1, k2, k3, k4, k5, k7, k8, k16, k31) = (
                    s.m.i32(0),
                    s.m.i32(1),
                    s.m.i32(2),
                    s.m.i32(3),
                    s.m.i32(4),
                    s.m.i32(5),
                    s.m.i32(7),
                    s.m.i32(8),
                    s.m.i32(16),
                    s.m.i32(31),
                );
                let yes = s.m.bool(true);
                let no = s.m.bool(false);
                // Dispatch thread id x.
                let tid = s.op(e, "threadId.i32", Attr::ReadNone, i32t, 93, &[k0]);
                let cb0 = s.op(e, "cbufferLoadLegacy.i32", Attr::ReadOnly, s.t.cbuf_ret, 59, &[ud, k0]);
                let seed = s.m.extract(e, cb0, 0);
                let limit = s.m.extract(e, cb0, 1);
                let dyn_div = s.m.extract(e, cb0, 2); // non-zero when loop runs; 0 when limit == 0
                let fbits = s.m.extract(e, cb0, 3);
                let enter = s.m.cmp(e, pred::IUGT, limit, k0);
                let (head, exit) = (s.m.new_block(), s.m.new_block());
                s.m.terminate(e, Term::CondBr(enter, head, exit));

                let i_phi = s.m.phi(head, i32t);
                let acc_phi = s.m.phi(head, i32t);
                // Loop-invariant CBV + pure math + algebraic/shift/compare/select chains!
                let cb_in = s.op(head, "cbufferLoadLegacy.i32", Attr::ReadOnly, s.t.cbuf_ret, 59, &[ud, k0]);
                let s_in = s.m.extract(head, cb_in, 0);
                let base = s.m.bin(head, Bin::Add, tid, s_in);
                // Heavy loop-invariant transcendental chain (big GPU speedup when hoisted!).
                let bf = s.m.cast(head, Cast::UiToFp, base, f32t);
                let s1 = s.op(head, "unary.f32", Attr::ReadNone, f32t, 13, &[bf]); // sin
                let c1 = s.op(head, "unary.f32", Attr::ReadNone, f32t, 12, &[bf]); // cos
                let s1_sq = s.m.bin(head, Bin::Mul, s1, s1);
                let c1_sq = s.m.bin(head, Bin::Mul, c1, c1);
                let sc_sum = s.m.bin(head, Bin::Add, s1_sq, c1_sq);
                let sq = s.op(head, "unary.f32", Attr::ReadNone, f32t, 24, &[sc_sum]);
                let inv_bits = s.m.cast(head, Cast::Bitcast, sq, i32t);
                // Algebraic + shift + strength-reduction + select/cmp/zext chains (loop-invariant!).
                let m8 = s.m.bin(head, Bin::Mul, base, k8);
                let sh = s.m.bin(head, Bin::Shl, m8, k2);
                let d8 = s.m.bin(head, Bin::UDiv, inv_bits, k8);
                let r16 = s.m.bin(head, Bin::URem, d8, k16);
                let a1 = s.m.bin(head, Bin::Add, r16, k3);
                let a2 = s.m.bin(head, Bin::Add, a1, k5);
                let a3 = s.m.bin(head, Bin::Sub, a2, k5);
                let x1 = s.m.bin(head, Bin::Xor, a3, k7);
                let x2 = s.m.bin(head, Bin::Xor, x1, k7);
                let c_lt = s.m.cmp(head, pred::IULT, x2, k16);
                let c_not = s.m.bin(head, Bin::Xor, c_lt, yes);
                let c_mir = s.m.cmp(head, pred::IULE, k16, x2); // matches c_not via canonical REUSE!
                let z = s.m.cast(head, Cast::ZExt, c_mir, i32t);
                let z1 = s.m.bin(head, Bin::And, z, k1);
                let z_ne = s.m.cmp(head, pred::EQ, z1, k0);
                let b_or = s.m.select(head, z_ne, yes, c_not);
                let b_and = s.m.select(head, b_or, c_lt, no);
                let pick = s.m.select(head, b_and, sh, x2);
                // Loop-invariant IEEE-754 float compare negation (tested with NaN lane!).
                let xf = s.m.cast(head, Cast::Bitcast, fbits, f32t);
                let yf = s.m.f32(1.0f32.to_bits());
                let f_lt = s.m.cmp(head, pred::OLT, xf, yf);
                let f_not = s.m.bin(head, Bin::Xor, f_lt, yes);
                let f_sel = s.m.select(head, f_not, k31, k4);
                // Dynamic-divisor negative control (safe only when loop runs since dyn_div != 0).
                let safe_in_loop = s.m.bin(head, Bin::UDiv, i_phi, dyn_div);
                // Loop-invariant heap handle creation inside loop (guaranteed executed in header).
                let h_uav = s.heap_handle(head, k0, false, false, (11 | 0x1000, 0));
                let _ = h_uav;

                let step = s.m.bin(head, Bin::Add, pick, f_sel);
                let step = s.m.bin(head, Bin::Add, step, safe_in_loop);
                let step = s.m.bin(head, Bin::Xor, step, i_phi);
                let next_acc = s.m.bin(head, Bin::Add, acc_phi, step);
                let next_i = s.m.bin(head, Bin::Add, i_phi, k1);
                let more = s.m.cmp(head, pred::IULT, next_i, limit);
                s.m.terminate(head, Term::CondBr(more, head, exit));
                s.m.set_phi(i_phi, vec![(k0, e), (next_i, head)]);
                s.m.set_phi(acc_phi, vec![(seed, e), (next_acc, head)]);

                let res = s.m.phi(exit, i32t);
                s.m.set_phi(res, vec![(seed, e), (next_acc, head)]);
                let uav = s.heap_handle(exit, k0, false, false, (11 | 0x1000, 0));
                let byte_off = s.m.bin(exit, Bin::Shl, tid, k2);
                let undef = s.m.undef(i32t);
                let mask1 = s.m.i8(1);
                s.op(
                    exit,
                    "rawBufferStore.i32",
                    Attr::NoUnwind,
                    s.t.void,
                    140,
                    &[uav, byte_off, undef, res, undef, undef, undef, mask1, k4],
                );
                s.m.terminate(exit, Term::Ret);
                // Run the selected passes before measuring census & finishing.
                let module_passes = passes & MODULE;
                if module_passes != 0 {
                    s.m.optimise(module_passes);
                }
                let insts = s.m.census().counts[0] as usize;
                let loop_insts = s.m.blocks[head].body.len();
                // Finish with `passes = 0` so we don't optimise twice!
                let dxil = with_shader_opt(0, || s.finish());
                let _ = iters;
                (dxil, insts, loop_insts)
            });
            let elapsed = t0.elapsed();
            let shader = HostShader {
                code_table: Vec::new(),
                stage: HwStage::Cs,
                dxil,
                user_data: (0..4)
                    .map(|d| crate::emit::UserData {
                        index: d,
                        slot: 0,
                        root: RootType::Constants,
                        dword: d,
                    })
                    .collect(),
                samplers: Vec::new(),
                static_samplers: Vec::new(),
                root_cbvs: Vec::new(),
                root_srvs: Vec::new(),
                root_uavs: Vec::new(),
                root_indexed_views: Vec::new(),
            };
            (shader, inst_count, loop_insts, elapsed)
        }

        /// Builds a realistic SM 6.6 LDS + redundant barrier + non-aliasing UAV store compute shader.
        fn build_lds_barrier_cs(passes: u32) -> (HostShader, usize, usize, std::time::Duration) {
            let t0 = std::time::Instant::now();
            let (dxil, inst_count, loop_insts) = with_shader_opt(passes, || {
                let mut s = Shader::new(false);
                s.threads = Some([64, 1, 1]);
                s.user_data = 4;
                s.lds_dwords = 64;
                let ud = s.user_data_handle();
                let lds = s.lds();
                let (e, i32t, void) = (s.entry, s.t.i32, s.t.void);
                let (k0, k1, k2, k4, k9, k11, k63, k80) = (
                    s.m.i32(0),
                    s.m.i32(1),
                    s.m.i32(2),
                    s.m.i32(4),
                    s.m.i32(9),
                    s.m.i32(11),
                    s.m.i32(63),
                    s.m.i32(80),
                );
                let tid = s.op(e, "threadId.i32", Attr::ReadNone, i32t, 93, &[k0]);
                let lane = s.m.bin(e, Bin::And, tid, k63);
                let cb0 = s.op(e, "cbufferLoadLegacy.i32", Attr::ReadOnly, s.t.cbuf_ret, 59, &[ud, k0]);
                let k = s.m.extract(e, cb0, 0);
                let iters = s.m.extract(e, cb0, 1);
                let uav = s.heap_handle(e, k0, false, false, (11 | 0x1000, 0));
                let undef = s.m.undef(i32t);
                let mask1 = s.m.i8(1);

                let (head, exit) = (s.m.new_block(), s.m.new_block());
                s.m.terminate(e, Term::Br(head));
                let i_phi = s.m.phi(head, i32t);
                let acc_phi = s.m.phi(head, i32t);
                let my_ptr = s.m.element(head, lds, lane);
                let peer = s.m.bin(head, Bin::Xor, lane, k1);
                let peer_ptr = s.m.element(head, lds, peer);
                let val1 = s.m.bin(head, Bin::Add, acc_phi, k);
                let val2 = s.m.bin(head, Bin::Add, val1, lane);
                // Dead overwritten LDS store followed by real store and reload (no space-3 store->load forwarding).
                s.m.store(head, my_ptr, val1);
                s.m.store(head, my_ptr, val2);
                let self_fwd = s.m.load(head, my_ptr);
                // Real barrier(11) + redundant adjacent barrier(9) + redundant barrier(9) (eliminated!).
                s.op(head, "barrier", Attr::NoDuplicate, void, 80, &[k11]);
                let mix = s.m.bin(head, Bin::Xor, self_fwd, i_phi);
                s.op(head, "barrier", Attr::NoDuplicate, void, 80, &[k9]);
                s.op(head, "barrier", Attr::NoDuplicate, void, 80, &[k9]);
                // Cross-lane LDS read after barrier (must NOT be forwarded across barrier!).
                let neighbor = s.m.load(head, peer_ptr);
                // Another real barrier before next iteration's write to my_ptr.
                s.op(head, "barrier", Attr::NoDuplicate, void, 80, &[k9]);
                let next_acc = s.m.bin(head, Bin::Add, mix, neighbor);
                let next_i = s.m.bin(head, Bin::Add, i_phi, k1);
                let more = s.m.cmp(head, pred::IULT, next_i, iters);
                s.m.terminate(head, Term::CondBr(more, head, exit));
                s.m.set_phi(i_phi, vec![(k0, e), (next_i, head)]);
                s.m.set_phi(acc_phi, vec![(tid, e), (next_acc, head)]);

                let byte_off = s.m.bin(exit, Bin::Shl, tid, k2);
                s.op(
                    exit,
                    "rawBufferStore.i32",
                    Attr::NoUnwind,
                    void,
                    140,
                    &[uav, byte_off, undef, next_acc, undef, undef, undef, mask1, k4],
                );
                let _ = k80;
                s.m.terminate(exit, Term::Ret);
                let module_passes = passes & MODULE;
                if module_passes != 0 {
                    s.m.optimise(module_passes);
                }
                let insts = s.m.census().counts[0] as usize;
                let loop_insts = s.m.blocks[head].body.len();
                let dxil = with_shader_opt(0, || s.finish());
                (dxil, insts, loop_insts)
            });
            let elapsed = t0.elapsed();
            let shader = HostShader {
                code_table: Vec::new(),
                stage: HwStage::Cs,
                dxil,
                user_data: (0..4)
                    .map(|d| crate::emit::UserData {
                        index: d,
                        slot: 0,
                        root: RootType::Constants,
                        dword: d,
                    })
                    .collect(),
                samplers: Vec::new(),
                static_samplers: Vec::new(),
                root_cbvs: Vec::new(),
                root_srvs: Vec::new(),
                root_uavs: Vec::new(),
                root_indexed_views: Vec::new(),
            };
            (shader, inst_count, loop_insts, elapsed)
        }

        /// Lowers a real synthetic RDNA2/GFX10 compute loop shader (with loop-invariant
        /// VALU arithmetic, selects, and UAV store) using `passes`.
        fn build_gfx10_loop_cs(passes: u32) -> (HostShader, std::time::Duration) {
            // RDNA2 wave32 compute shader (32 threads):
            //   s0..s3 = root constants (seed, iters, unused, unused)
            //   s4 = descriptor table address (raw UAV at heap index 0)
            //   v0 = thread id x
            //   v1 = seed, v2 = 0 (acc), s12 = 0 (counter), s13 = iters
            // loop:
            //   v3 = (v0 + s0) * 8 + 7  (loop-invariant!)
            //   v4 = (v3 ^ 5) ^ 5       (loop-invariant algebraic!)
            //   v2 = v2 + v4 + s12
            //   s12 = s12 + 1
            //   s_cmp_lt_u32 s12, s13
            //   s_cbranch_scc1 loop
            //   buffer_store_dword v2, v0*4, s[8:11], 0 offen
            //   s_endpgm
            let words: [u32; 22] = [
                0xBE85_0380, // s_mov_b32 s5, 0
                0xF408_0202,
                0xFA00_0000, // s_load_dwordx4 s[8:11], s[4:5], 0
                0xBE8C_0380, // s_mov_b32 s12, 0 (i = 0)
                0xBE8D_0301, // s_mov_b32 s13, s1 (iters)
                0x7E04_0280, // v_mov_b32 v2, 0 (acc = 0)
                // loop body (pc = 6):
                0x4A06_0000, // v_add_nc_u32 v3, s0, v0
                0x3406_0683, // v_lshlrev_b32 v3, 3, v3
                0x4A06_0687, // v_add_nc_u32 v3, 7, v3
                0x3A08_0685, // v_xor_b32 v4, 5, v3
                0x3A08_0885, // v_xor_b32 v4, 5, v4
                0x4A04_0802, // v_add_nc_u32 v2, v2, v4  (VOP2: src0=v2? 0x102 -> use v4 + v2)
                0x4A04_040C, // v_add_nc_u32 v2, s12, v2
                0x800C_810C, // s_add_u32 s12, s12, 1
                0xBF0A_0D0C, // s_cmp_lt_u32 s12, s13
                0xBF85_FFF6, // s_cbranch_scc1 -10 (back to pc=6)
                // exit:
                0x340A_0082, // v_lshlrev_b32 v5, 2, v0
                0xE070_1000,
                0x8002_0205, // buffer_store_dword v2, v5, s[8:11], 0 offen
                0xBF81_0000, // s_endpgm
                0xBF81_0000, // padding
                0xBF81_0000,
            ];
            let mut words = words[..20].to_vec();
            // Fix VOP2 v_add_nc_u32 v2, v2, v4: src0 = 256 + 2 = 0x102, vsrc1 = 4 -> 0x4A04_0902.
            words[11] = 0x4A04_0902;
            let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            let native = NativeProgram {
                stage: HwStage::Cs,
                wave64: false,
                vgprs: 6,
                layout: vec![
                    RootParam {
                        root: RootType::Constants,
                        table_offset_dwords: 0,
                        sgprs: 4,
                        base_register: 0,
                        user_data: 0,
                        slot: 0,
                    },
                    RootParam {
                        root: RootType::Table,
                        table_offset_dwords: 0,
                        sgprs: 1,
                        base_register: 0,
                        user_data: 4,
                        slot: 1,
                    },
                ],
                used: vec![UsedResource {
                    kind: ResourceType::Uav,
                    root: RootType::Table,
                    table_offset_dwords: 0,
                    lower_bound: 0,
                    stride: 0,
                    dwords: 4,
                    user_data: 4,
                    slot: 1,
                }],
                io: StageIo::Cs(ComputeIo {
                    rsrc2: 5 << 1,
                    threads: [32, 1, 1],
                }),
                code,
            };
            let t0 = std::time::Instant::now();
            let lowered = with_shader_opt(passes, || {
                let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
                let st = structure::structure(&p).expect("structure");
                let res = resource::track(&p, &native.layout, native.stage, Some(&st))
                    .expect("resource::track");
                let io = io::raise(&p, &native).expect("io::raise");
                lower::lower(&lower::Parts {
                    native: &native,
                    p: &p,
                    st: &st,
                    io: &io,
                    res: &res,
                    inputs: Vec::new(),
                    outputs: Vec::new(),
                    prims: Vec::new(),
                    mesh_stride: 0,
                })
                .expect("lower")
            });
            let elapsed = t0.elapsed();
            let shader = HostShader {
                code_table: Vec::new(),
                stage: HwStage::Cs,
                dxil: lowered.dxil,
                user_data: lowered.user_data,
                samplers: lowered.samplers,
                static_samplers: Vec::new(),
                root_cbvs: lowered.root_cbvs,
                root_srvs: lowered.root_srvs,
                root_uavs: lowered.root_uavs,
                root_indexed_views: Vec::new(),
            };
            (shader, elapsed)
        }

        /// Executes a compute pipeline with D3D12 hardware GPU timestamp queries and
        /// returns `(uav_output_first_run, median_gpu_us)`. When `extra_srvs > 0`,
        /// places that many 32-dword structured SRVs at view-heap slots `0..extra_srvs`
        /// and the raw UAV at slot `extra_srvs`.
        #[allow(clippy::too_many_arguments)]
        fn dispatch_timed(
            host: &Host,
            shader: &HostShader,
            root_consts: &[u32],
            uav_dwords: u32,
            extra_srvs: usize,
            groups: [u32; 3],
            warmups: usize,
            samples: usize,
        ) -> Result<(Vec<u32>, f64), String> {
            use windows::Win32::Graphics::Direct3D12::*;
            use windows::Win32::Graphics::Dxgi::Common::*;
            use windows::core::Interface;

            let err = |e: windows::core::Error| e.message().to_string();
            let (root, pso) = host.compute_pipeline(shader)?;
            let dev = &host.device;
            // SAFETY: standard D3D12 resource/command/query lifetime management;
            // GPU completion is fenced before every map/readback.
            unsafe {
                let queue: ID3D12CommandQueue = dev
                    .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                        Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                        ..Default::default()
                    })
                    .map_err(err)?;
                let freq = queue.GetTimestampFrequency().map_err(err)?;
                let alloc: ID3D12CommandAllocator = dev
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                    .map_err(err)?;
                let list: ID3D12GraphicsCommandList = dev
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &pso)
                    .map_err(err)?;
                list.Close().map_err(err)?;

                let make_buf = |heap: D3D12_HEAP_TYPE, bytes: u64, flags, state| {
                    let mut r: Option<ID3D12Resource> = None;
                    let desc = D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: bytes,
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        Flags: flags,
                        ..Default::default()
                    };
                    dev.CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() },
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        state,
                        None,
                        &mut r,
                    )
                    .map_err(err)?;
                    r.ok_or_else(|| "no buffer".to_owned())
                };

                let uav_bytes = u64::from(uav_dwords) * 4;
                let uav = make_buf(
                    D3D12_HEAP_TYPE_DEFAULT,
                    uav_bytes,
                    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_COMMON,
                )?;
                let uav_rb = make_buf(
                    D3D12_HEAP_TYPE_READBACK,
                    uav_bytes,
                    D3D12_RESOURCE_FLAG_NONE,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )?;
                let ts_rb = make_buf(
                    D3D12_HEAP_TYPE_READBACK,
                    16,
                    D3D12_RESOURCE_FLAG_NONE,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )?;
                let view_heap: ID3D12DescriptorHeap = dev
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: (extra_srvs + 1) as u32,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        ..Default::default()
                    })
                    .map_err(err)?;
                let inc = dev.GetDescriptorHandleIncrementSize(
                    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                ) as usize;
                let mut cpu = view_heap.GetCPUDescriptorHandleForHeapStart();
                let mut keep_srvs = Vec::with_capacity(extra_srvs);
                for _ in 0..extra_srvs {
                    let srv = make_buf(
                        D3D12_HEAP_TYPE_UPLOAD,
                        256,
                        D3D12_RESOURCE_FLAG_NONE,
                        D3D12_RESOURCE_STATE_GENERIC_READ,
                    )?;
                    let srv_desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                        Format: DXGI_FORMAT_UNKNOWN,
                        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                            Buffer: D3D12_BUFFER_SRV {
                                FirstElement: 0,
                                NumElements: 32,
                                StructureByteStride: 4,
                                Flags: D3D12_BUFFER_SRV_FLAG_NONE,
                            },
                        },
                    };
                    dev.CreateShaderResourceView(&srv, Some(&srv_desc), cpu);
                    cpu.ptr += inc;
                    keep_srvs.push(srv);
                }
                let uav_desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                    Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_UAV {
                            NumElements: uav_dwords,
                            Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                            ..Default::default()
                        },
                    },
                };
                dev.CreateUnorderedAccessView(&uav, None, Some(&uav_desc), cpu);
                let _ = &keep_srvs;
                let mut qheap: Option<ID3D12QueryHeap> = None;
                dev.CreateQueryHeap(
                    &D3D12_QUERY_HEAP_DESC {
                        Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                        Count: 2,
                        NodeMask: 0,
                    },
                    &mut qheap,
                )
                .map_err(err)?;
                let qheap = qheap.ok_or_else(|| "no query heap".to_owned())?;
                let fence: ID3D12Fence =
                    dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).map_err(err)?;
                let mut fence_val = 0u64;
                let mut times_us = Vec::with_capacity(samples);
                let mut first_out = Vec::new();
                let mut ud = vec![0u32; shader.user_data_dwords().max(1) as usize];
                for u in &shader.user_data {
                    ud[u.index as usize] = match (u.root, u.slot) {
                        (RootType::Constants, 0) => root_consts[u.dword as usize],
                        (RootType::Table, _) => 0,
                        _ => 0,
                    };
                }

                for run_idx in 0..(warmups + samples) {
                    alloc.Reset().map_err(err)?;
                    list.Reset(&alloc, &pso).map_err(err)?;
                    list.SetDescriptorHeaps(&[Some(view_heap.clone())]);
                    list.SetComputeRootSignature(&root);
                    list.SetComputeRoot32BitConstants(0, ud.len() as u32, ud.as_ptr().cast(), 0);
                    list.EndQuery(&qheap, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                    list.Dispatch(groups[0], groups[1], groups[2]);
                    list.EndQuery(&qheap, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                    list.ResolveQueryData(&qheap, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &ts_rb, 0);
                    if run_idx == 0 {
                        let barrier = D3D12_RESOURCE_BARRIER {
                            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                                Transition: std::mem::ManuallyDrop::new(
                                    D3D12_RESOURCE_TRANSITION_BARRIER {
                                        pResource: std::mem::transmute_copy(&uav),
                                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                                        StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                        StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                                    },
                                ),
                            },
                        };
                        list.ResourceBarrier(&[barrier]);
                        list.CopyBufferRegion(&uav_rb, 0, &uav, 0, uav_bytes);
                        let back = D3D12_RESOURCE_BARRIER {
                            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                                Transition: std::mem::ManuallyDrop::new(
                                    D3D12_RESOURCE_TRANSITION_BARRIER {
                                        pResource: std::mem::transmute_copy(&uav),
                                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                                        StateBefore: D3D12_RESOURCE_STATE_COPY_SOURCE,
                                        StateAfter: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                    },
                                ),
                            },
                        };
                        list.ResourceBarrier(&[back]);
                    }
                    list.Close().map_err(err)?;
                    queue.ExecuteCommandLists(&[Some(list.cast().map_err(err)?)]);
                    fence_val += 1;
                    queue.Signal(&fence, fence_val).map_err(err)?;
                    while fence.GetCompletedValue() < fence_val {
                        if let Err(e) = dev.GetDeviceRemovedReason() {
                            return Err(format!("device removed: {}", err(e)));
                        }
                        std::thread::yield_now();
                    }
                    if run_idx == 0 {
                        let mut p = std::ptr::null_mut();
                        uav_rb.Map(0, None, Some(&mut p)).map_err(err)?;
                        first_out =
                            std::slice::from_raw_parts(p.cast::<u32>(), uav_dwords as usize)
                                .to_vec();
                        uav_rb.Unmap(0, None);
                    }
                    if run_idx >= warmups {
                        let mut p = std::ptr::null_mut();
                        ts_rb.Map(0, None, Some(&mut p)).map_err(err)?;
                        let ts = *p.cast::<[u64; 2]>();
                        ts_rb.Unmap(0, None);
                        let us = (ts[1].saturating_sub(ts[0]) as f64) * 1e6 / (freq as f64);
                        times_us.push(us);
                    }
                }
                times_us.sort_by(|a, b| a.total_cmp(b));
                let median = times_us[times_us.len() / 2];
                Ok((first_out, median))
            }
        }

        #[test]
        fn dxil_opt_hw_gpu_bit_exact_parity_and_validation() {
            let _one = crate::emit::valu_tests::ONE_AT_A_TIME
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let (loop_none, insts_loop_0, loop_body_0, _) = build_loop_licm_fold_cs(0, 64);
            let (loop_all, insts_loop_all, loop_body_all, _) = build_loop_licm_fold_cs(ALL, 64);
            assert!(
                insts_loop_all < insts_loop_0 && loop_body_all < loop_body_0,
                "expected instruction & loop-body reduction: total {insts_loop_all}/{insts_loop_0}, loop {loop_body_all}/{loop_body_0}"
            );
            validate_dxil(&loop_none.dxil);
            validate_dxil(&loop_all.dxil);

            let (lds_none, insts_lds_0, lds_body_0, _) = build_lds_barrier_cs(0);
            let (lds_all, insts_lds_all, lds_body_all, _) = build_lds_barrier_cs(ALL);
            assert!(
                insts_lds_all < insts_lds_0 && lds_body_all < lds_body_0,
                "expected LDS/barrier reduction: total {insts_lds_all}/{insts_lds_0}, loop {lds_body_all}/{lds_body_0}"
            );
            validate_dxil(&lds_none.dxil);
            validate_dxil(&lds_all.dxil);

            let (gfx_none, _) = build_gfx10_loop_cs(0);
            let (gfx_all, _) = build_gfx10_loop_cs(DEFAULT);
            assert!(gfx_all.dxil.len() < gfx_none.dxil.len());
            validate_dxil(&gfx_none.dxil);
            validate_dxil(&gfx_all.dxil);

            let Some(host) = hw_host() else { return };

            // 1) Loop + LICM + FOLD + NaN + guarded dynamic divisor parity:
            //    Test both `limit = 64, dyn_div = 5, NaN` AND `limit = 0, dyn_div = 0`
            //    (proves LICM did NOT speculatively hoist `udiv` by 0 out of the loop!).
            for consts in [
                [17, 64, 5, f32::NAN.to_bits()],
                [42, 64, 3, 0.5f32.to_bits()],
                [99, 0, 0, 2.0f32.to_bits()],
            ] {
                let (out0, _) =
                    dispatch_timed(&host, &loop_none, &consts, 256, 0, [4, 1, 1], 1, 1).unwrap();
                let (out_all, _) =
                    dispatch_timed(&host, &loop_all, &consts, 256, 0, [4, 1, 1], 1, 1).unwrap();
                assert_eq!(out_all, out0, "loop shader parity mismatch for {consts:?}");
            }

            // 2) LDS forwarding + redundant barrier elimination parity:
            let lds_consts = [13, 32, 0, 0];
            let (lds_out0, _) =
                dispatch_timed(&host, &lds_none, &lds_consts, 256, 0, [4, 1, 1], 1, 1).unwrap();
            let (lds_out_all, _) =
                dispatch_timed(&host, &lds_all, &lds_consts, 256, 0, [4, 1, 1], 1, 1).unwrap();
            assert_eq!(lds_out_all, lds_out0, "LDS/barrier shader parity mismatch");

            // 3) Real GFX10 translated compute loop parity:
            let (root0, pso0) = host.compute_pipeline(&gfx_none).unwrap();
            let (root_a, pso_a) = host.compute_pipeline(&gfx_all).unwrap();
            let ud = vec![11u32, 32, 0, 0, 0, 0, 0, 0];
            let g0 = host
                .dispatch(
                    &root0,
                    &pso0,
                    &Dispatch {
                        roots: vec![(0, Root::Constants(ud.clone()))],
                        views: &[View::RawUav(32)],
                        samplers: &[],
                        groups: [1, 1, 1],
                    },
                )
                .unwrap();
            let ga = host
                .dispatch(
                    &root_a,
                    &pso_a,
                    &Dispatch {
                        roots: vec![(0, Root::Constants(ud))],
                        views: &[View::RawUav(32)],
                        samplers: &[],
                        groups: [1, 1, 1],
                    },
                )
                .unwrap();
            assert_eq!(ga[0], g0[0], "GFX10 translated compute loop parity mismatch");
            // Verify against analytical result: for lane l, each iter adds ((l+11)*8 + 7) + iter.
            for (l, &got) in ga[0].iter().enumerate() {
                let inv = (l as u32 + 11).wrapping_mul(8).wrapping_add(7);
                let want: u32 = (0..32u32).map(|it| inv.wrapping_add(it)).fold(0u32, u32::wrapping_add);
                assert_eq!(got, want, "lane {l} analytical mismatch");
            }

            // 4) Real GFX10 waterfall compute shader parity (`opt=0` vs `opt=ALL`):
            let wf_build = |passes: u32| -> HostShader {
                let words = crate::resource::tests::WATERFALL_JOINED_BUFFER_WAVE32;
                let table = |user_data: u8| RootParam {
                    root: RootType::Table,
                    table_offset_dwords: 0,
                    sgprs: 1,
                    base_register: 0,
                    user_data,
                    slot: user_data,
                };
                let range = |kind, table_offset_dwords, dwords, stride, user_data| UsedResource {
                    kind,
                    root: RootType::Table,
                    table_offset_dwords,
                    lower_bound: 0,
                    stride,
                    dwords,
                    user_data,
                    slot: user_data,
                };
                let native = NativeProgram {
                    stage: HwStage::Cs,
                    wave64: false,
                    vgprs: 32,
                    layout: vec![table(0), table(1)],
                    used: vec![
                        range(ResourceType::Srv, 0, 4, 4, 0),
                        range(ResourceType::Uav, 16, 4, 0, 0),
                        range(ResourceType::Sampler, 0, 4, 0, 1),
                    ],
                    io: StageIo::Cs(ComputeIo {
                        rsrc2: 2 << 1,
                        threads: [32, 1, 1],
                    }),
                    code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
                };
                let lowered = with_shader_opt(passes, || {
                    let p = ir::build(&native.code, native.wave64, native.vgprs).unwrap();
                    let st = structure::structure(&p).unwrap();
                    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
                    let io = io::raise(&p, &native).unwrap();
                    lower::lower(&lower::Parts {
                        native: &native,
                        p: &p,
                        st: &st,
                        io: &io,
                        res: &res,
                        inputs: Vec::new(),
                        outputs: Vec::new(),
                        prims: Vec::new(),
                        mesh_stride: 0,
                    })
                    .unwrap()
                });
                let shader = HostShader {
                    code_table: Vec::new(),
                    stage: HwStage::Cs,
                    dxil: lowered.dxil,
                    user_data: lowered.user_data,
                    samplers: lowered.samplers,
                    static_samplers: Vec::new(),
                    root_cbvs: lowered.root_cbvs,
                    root_srvs: lowered.root_srvs,
                    root_uavs: lowered.root_uavs,
                    root_indexed_views: Vec::new(),
                };
                validate_dxil(&shader.dxil);
                shader
            };
            let wf0 = wf_build(0);
            let wfa = wf_build(DEFAULT);
            assert!(wfa.dxil.len() < wf0.dxil.len(), "waterfall shader should shrink");
            let first: Vec<u32> = (0..32).map(|i| 100 + i).collect();
            let second: Vec<u32> = (0..32).map(|i| 200 + i).collect();
            let wf_views = [
                View::Buffer {
                    data: &first,
                    stride: crate::emit::host::Stride::Structured(4),
                },
                View::Buffer {
                    data: &second,
                    stride: crate::emit::host::Stride::Structured(4),
                },
                View::RawUav(32),
            ];
            let (wf_r0, wf_p0) = host.compute_pipeline(&wf0).unwrap();
            let (wf_ra, wf_pa) = host.compute_pipeline(&wfa).unwrap();
            let wf_ud0 = vec![0u32; wf0.user_data_dwords().max(1) as usize];
            let wf_uda = vec![0u32; wfa.user_data_dwords().max(1) as usize];
            let out_wf0 = host
                .dispatch(
                    &wf_r0,
                    &wf_p0,
                    &Dispatch {
                        roots: vec![(0, Root::Constants(wf_ud0))],
                        views: &wf_views,
                        samplers: &[],
                        groups: [1, 1, 1],
                    },
                )
                .unwrap();
            let out_wfa = host
                .dispatch(
                    &wf_ra,
                    &wf_pa,
                    &Dispatch {
                        roots: vec![(0, Root::Constants(wf_uda))],
                        views: &wf_views,
                        samplers: &[],
                        groups: [1, 1, 1],
                    },
                )
                .unwrap();
            assert_eq!(out_wfa[0], out_wf0[0], "waterfall compute shader parity mismatch");
        }

        #[test]
        fn split_lds_wave32_read_after_read_barrier_coalescing_and_parity() {
            let _one = crate::emit::valu_tests::ONE_AT_A_TIME
                .lock()
                .unwrap_or_else(|e| e.into_inner());

            let dump_lds_pattern = |container: &[u8]| -> Option<String> {
                let dxc = match std::env::var_os("VICTORY_PC_DXC") {
                    Some(p) => std::path::PathBuf::from(p),
                    None => validator::Validator::default_path()?.with_file_name("dxc.exe"),
                };
                if !dxc.exists() {
                    return None;
                }
                let file = std::env::temp_dir().join(format!(
                    "victory-rar-{}-{:?}.dxil",
                    std::process::id(),
                    std::thread::current().id()
                ));
                std::fs::write(&file, container).ok()?;
                let out = std::process::Command::new(dxc)
                    .arg("-dumpbin")
                    .arg(&file)
                    .output()
                    .ok()?;
                let _ = std::fs::remove_file(&file);
                assert!(
                    out.status.success(),
                    "dxc -dumpbin failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                let text = String::from_utf8_lossy(&out.stdout);
                Some(
                    text.lines()
                        .filter_map(|line| {
                            let t = line.trim_start();
                            if t.contains("call void @dx.op.barrier(") {
                                Some('B')
                            } else if line.contains("load i32, i32 addrspace(3)*") {
                                Some('R')
                            } else if t.starts_with("store i32") && line.contains("addrspace(3)*") {
                                Some('W')
                            } else if t.contains("atomicrmw ") && line.contains("addrspace(3)*") {
                                Some('A')
                            } else {
                                None
                            }
                        })
                        .collect(),
                )
            };

            let lower_split_lds_cs = |body: &[u32], passes: u32| -> HostShader {
                let mut words = vec![
                    0xBE85_0380, // s_mov_b32 s5, 0
                    0x3D << 26 | 0x02 << 18 | 8 << 6 | 2,
                    125 << 25, // s_load_dwordx4 s[8:11], s[4:5], 0
                ];
                words.extend_from_slice(body);
                words.push(0xBF81_0000); // s_endpgm
                let native = NativeProgram {
                    stage: HwStage::Cs,
                    wave64: true,
                    vgprs: 16,
                    layout: vec![
                        RootParam {
                            root: RootType::Constants,
                            table_offset_dwords: 0,
                            sgprs: 4,
                            base_register: 0,
                            user_data: 0,
                            slot: 0,
                        },
                        RootParam {
                            root: RootType::Table,
                            table_offset_dwords: 0,
                            sgprs: 1,
                            base_register: 0,
                            user_data: 4,
                            slot: 1,
                        },
                    ],
                    used: vec![UsedResource {
                        kind: ResourceType::Uav,
                        root: RootType::Table,
                        table_offset_dwords: 0,
                        lower_bound: 0,
                        stride: 0,
                        dwords: 4,
                        user_data: 4,
                        slot: 1,
                    }],
                    io: StageIo::Cs(ComputeIo {
                        rsrc2: (5 << 1) | (1 << 15), // 5 user SGPRs + 64 dwords LDS
                        threads: [64, 1, 1],
                    }),
                    code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
                };
                let lowered = with_shader_opt(passes, || {
                    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
                    let st = structure::structure(&p).expect("structure");
                    let res = resource::track(&p, &native.layout, native.stage, Some(&st))
                        .expect("resource::track");
                    let io = io::raise(&p, &native).expect("io::raise");
                    let was = lower::TEST_HOST_WAVE.replace(Some(32));
                    let res_lower = lower::lower(&lower::Parts {
                        native: &native,
                        p: &p,
                        st: &st,
                        io: &io,
                        res: &res,
                        inputs: Vec::new(),
                        outputs: Vec::new(),
                        prims: Vec::new(),
                        mesh_stride: 0,
                    });
                    lower::TEST_HOST_WAVE.set(was);
                    res_lower.expect("lower split_lds Wave32")
                });
                assert_eq!(lowered.wave_size, Some(32), "expected Wave32 split_lds lowering");
                let shader = HostShader {
                    code_table: Vec::new(),
                    stage: HwStage::Cs,
                    dxil: lowered.dxil,
                    user_data: lowered.user_data,
                    samplers: lowered.samplers,
                    static_samplers: Vec::new(),
                    root_cbvs: lowered.root_cbvs,
                    root_srvs: lowered.root_srvs,
                    root_uavs: lowered.root_uavs,
                    root_indexed_views: Vec::new(),
                };
                validate_dxil(&shader.dxil);
                shader
            };

            // 1) Adjacent `write -> read -> read -> overwrite -> read`:
            //    Thread `t` writes `t`, reads partner `t ^ 32` (`v4`) and own `t` (`v5`),
            //    overwrites own slot with `v4 + 25`, then reads partner `t + 25` (`v6`).
            let rar_words: [u32; 20] = [
                0x3404_0082, // v2 = t * 4
                0x3A06_00A0, // v3 = t ^ 32
                0x3406_0682, // v3 = (t ^ 32) * 4
                0xD834_0000,
                0x0000_0002, // ds_write_b32 v2, v0
                0xD8D8_0000,
                0x0400_0003, // ds_read_b32 v4, v3
                0xD8D8_0000,
                0x0500_0002, // ds_read_b32 v5, v2
                0x4A0E_0899, // v7 = v4 + 25
                0xD834_0000,
                0x0000_0702, // ds_write_b32 v2, v7
                0xD8D8_0000,
                0x0600_0003, // ds_read_b32 v6, v3
                0xE070_1000,
                0x8002_0402, // out[t] = v4
                0xE070_1100,
                0x8002_0502, // out[64 + t] = v5
                0xE070_1200,
                0x8002_0602, // out[128 + t] = v6
            ];
            let mut alu_between_words = rar_words.to_vec();
            // Move pure VALU `v_mov_b32 v8, 7` between the two `ds_read_b32` instructions.
            alu_between_words.insert(7, 0x7E10_0287);

            // End-of-shader `write -> read -> read -> UAV stores -> s_endpgm` (3 -> 2 barriers).
            let rar_end_words: [u32; 13] = [
                0x3404_0082, // v2 = t * 4
                0x3A06_00A0, // v3 = t ^ 32
                0x3406_0682, // v3 = (t ^ 32) * 4
                0xD834_0000,
                0x0000_0002, // ds_write_b32 v2, v0
                0xD8D8_0000,
                0x0400_0003, // ds_read_b32 v4, v3
                0xD8D8_0000,
                0x0500_0002, // ds_read_b32 v5, v2
                0xE070_1000,
                0x8002_0402, // out[t] = v4
                0xE070_1100,
                0x8002_0502, // out[64 + t] = v5
            ];

            // Negative 1: `write -> read -> write -> read` (keeps all 4 barriers).
            let neg_wrwr_words: [u32; 16] = [
                0x3404_0082, // v2 = t * 4
                0x3A06_00A0, // v3 = t ^ 32
                0x3406_0682, // v3 = (t ^ 32) * 4
                0xD834_0000,
                0x0000_0002, // ds_write_b32 v2, v0
                0xD8D8_0000,
                0x0400_0003, // ds_read_b32 v4, v3
                0x4A0E_0899, // v7 = v4 + 25
                0xD834_0000,
                0x0000_0702, // ds_write_b32 v2, v7
                0xD8D8_0000,
                0x0600_0003, // ds_read_b32 v6, v3
                0xE070_1000,
                0x8002_0402, // out[t] = v4
                0xE070_1200,
                0x8002_0602, // out[128 + t] = v6
            ];

            // Negative 2: LDS atomic (`ds_add_u32`) between two reads keeps all 4 barriers.
            let neg_atomic_words: [u32; 16] = [
                0x3404_0082, // v2 = t * 4
                0x3A06_00A0, // v3 = t ^ 32
                0x3406_0682, // v3 = (t ^ 32) * 4
                0x7E10_0287, // v8 = 7
                0xD834_0000,
                0x0000_0002, // ds_write_b32 v2, v0
                0xD8D8_0000,
                0x0400_0003, // ds_read_b32 v4, v3
                0xD800_0000,
                0x0000_0802, // ds_add_u32 v2, v8
                0xD8D8_0000,
                0x0500_0002, // ds_read_b32 v5, v2 (t + 7)
                0xE070_1000,
                0x8002_0402, // out[t] = v4
                0xE070_1100,
                0x8002_0502, // out[64 + t] = v5
            ];

            // Negative 3: UAV `buffer_load_dword` call between two reads keeps all 5 barriers.
            // The loaded value goes into `out[128 + t]`: an unread load is dead code, which
            // `DEAD` drops inside `optimise`'s rounds, and the next round then rightly drops the
            // barrier between the reads. It adds 0: thread `t` loads `out[t]`, which starts at 0
            // and which only thread `t` writes, after this load.
            let mut neg_uav_load_words = rar_words.to_vec();
            neg_uav_load_words.splice(7..7, [0xE030_1000, 0x8002_0802]); // buffer_load_dword v8, v2, s[8:11], 0 offen
            let store_v6 = neg_uav_load_words.len() - 2;
            neg_uav_load_words.insert(store_v6, 0x4A0C_0D08); // v6 = v8 + v6

            let hw = hw_host();
            let warp = Host::new(true).ok();

            let check_192 = |out: &[u32], ctx: &str| {
                for t in 0..64u32 {
                    let i = t as usize;
                    assert_eq!(
                        [out[i], out[64 + i], out[128 + i]],
                        [t ^ 32, t, t + 25],
                        "{ctx}, thread {t}"
                    );
                }
            };

            for (label, body, unopt_pat, opt_pat) in [
                ("adjacent_rar", rar_words.as_slice(), "BWBRBRBWBR", "BWBRRBWBR"),
                (
                    "pure_alu_between_reads",
                    alu_between_words.as_slice(),
                    "BWBRBRBWBR",
                    "BWBRRBWBR",
                ),
                ("rar_before_ret", rar_end_words.as_slice(), "BWBRBR", "BWBRR"),
                (
                    "neg_write_between_reads",
                    neg_wrwr_words.as_slice(),
                    "BWBRBWBR",
                    "BWBRBWBR",
                ),
                (
                    "neg_atomic_between_reads",
                    neg_atomic_words.as_slice(),
                    "BWBRBABR",
                    "BWBRBABR",
                ),
                (
                    "neg_uav_load_between_reads",
                    neg_uav_load_words.as_slice(),
                    "BWBRBRBWBR",
                    "BWBRBRBWBR",
                ),
            ] {
                let s0 = lower_split_lds_cs(body, 0);
                let sb = lower_split_lds_cs(body, BARRIERS);
                let sa = lower_split_lds_cs(body, DEFAULT);
                assert!(
                    sa.dxil.len() <= s0.dxil.len(),
                    "{label}: ALL passes should not grow DXIL ({} vs {})",
                    sa.dxil.len(),
                    s0.dxil.len()
                );
                if let Some(p0) = dump_lds_pattern(&s0.dxil) {
                    let pb = dump_lds_pattern(&sb.dxil).expect("BARRIERS dump");
                    let pa = dump_lds_pattern(&sa.dxil).expect("ALL dump");
                    assert_eq!(p0, unopt_pat, "{label} mask=0 pattern");
                    assert_eq!(pb, opt_pat, "{label} mask=BARRIERS pattern");
                    assert_eq!(pa, opt_pat, "{label} mask=ALL pattern");
                    eprintln!("{label}: opt=0 `{p0}` -> BARRIERS `{pb}`, ALL `{pa}`");
                }
                for (host_name, host_opt) in [("hw", hw.as_ref()), ("warp", warp.as_ref())] {
                    let Some(h) = host_opt else { continue };
                    let Ok((r0, p0)) = h.compute_pipeline(&s0) else {
                        // Older Windows 10 WARP refuses explicit `WaveSize(32)`;
                        // WARP execution is additionally covered below without `WaveSize`.
                        assert_ne!(
                            host_name, "hw",
                            "{label}: hardware Wave32 GPU rejected PSO"
                        );
                        continue;
                    };
                    let (rb, pb) = h.compute_pipeline(&sb).expect("BARRIERS PSO");
                    let (ra, pa) = h.compute_pipeline(&sa).expect("ALL PSO");
                    let run_one = |r: &_, p: &_, sh: &HostShader| -> Vec<u32> {
                        let ud = vec![0u32; sh.user_data_dwords().max(1) as usize];
                        h.dispatch(
                            r,
                            p,
                            &Dispatch {
                                roots: vec![(0, Root::Constants(ud))],
                                views: &[View::RawUav(192)],
                                samplers: &[],
                                groups: [1, 1, 1],
                            },
                        )
                        .expect("dispatch")[0]
                            .clone()
                    };
                    let out0 = run_one(&r0, &p0, &s0);
                    let outb = run_one(&rb, &pb, &sb);
                    let outa = run_one(&ra, &pa, &sa);
                    assert_eq!(outb, out0, "{label} ({host_name}): BARRIERS vs 0 mismatch");
                    assert_eq!(outa, out0, "{label} ({host_name}): ALL vs 0 mismatch");
                    if label == "adjacent_rar"
                        || label == "pure_alu_between_reads"
                        || label == "neg_uav_load_between_reads"
                    {
                        check_192(&outa, &format!("{label} ({host_name})"));
                    } else if label == "rar_before_ret" {
                        for t in 0..64u32 {
                            let i = t as usize;
                            assert_eq!([outa[i], outa[64 + i]], [t ^ 32, t], "{label} thread {t}");
                        }
                    } else if label == "neg_atomic_between_reads" {
                        for t in 0..64u32 {
                            let i = t as usize;
                            assert_eq!(
                                [outa[i], outa[64 + i]],
                                [t ^ 32, t + 7],
                                "{label} thread {t}"
                            );
                        }
                    }
                }
            }

            // Unconditional WARP execution (wave-width-neutral SM 6.6 `write -> read -> read -> overwrite -> read`,
            // 5 -> 4 barriers) so even Windows 10 WARP without `WaveSize(32)` executes every lane & dword.
            let warp = Host::new(true).expect("Microsoft D3D12 WARP adapter required");
            let build_warp_rar_cs = |passes: u32| -> (HostShader, usize) {
                let (dxil, barriers_left): (Vec<u8>, usize) = with_shader_opt(passes, || {
                    let mut s = Shader::new(false);
                    s.threads = Some([64, 1, 1]);
                    s.user_data = 1;
                    s.lds_dwords = 64;
                    let lds = s.lds();
                    let (e, i32t, void) = (s.entry, s.t.i32, s.t.void);
                    let (k0, k2, k4, k9, k25, k32, k64, k128, k80) = (
                        s.m.i32(0),
                        s.m.i32(2),
                        s.m.i32(4),
                        s.m.i32(9),
                        s.m.i32(25),
                        s.m.i32(32),
                        s.m.i32(64),
                        s.m.i32(128),
                        s.m.i32(80),
                    );
                    let _ = k80;
                    let tid = s.op(e, "threadId.i32", Attr::ReadNone, i32t, 93, &[k0]);
                    let partner = s.m.bin(e, Bin::Xor, tid, k32);
                    let self_ptr = s.m.element(e, lds, tid);
                    let peer_ptr = s.m.element(e, lds, partner);

                    s.op(e, "barrier", Attr::NoDuplicate, void, 80, &[k9]);
                    s.m.store(e, self_ptr, tid);
                    s.op(e, "barrier", Attr::NoDuplicate, void, 80, &[k9]);
                    let r_peer = s.m.load(e, peer_ptr);
                    s.op(e, "barrier", Attr::NoDuplicate, void, 80, &[k9]);
                    let r_self = s.m.load(e, self_ptr);
                    let overwritten = s.m.bin(e, Bin::Add, r_peer, k25);
                    s.op(e, "barrier", Attr::NoDuplicate, void, 80, &[k9]);
                    s.m.store(e, self_ptr, overwritten);
                    s.op(e, "barrier", Attr::NoDuplicate, void, 80, &[k9]);
                    let r_after = s.m.load(e, peer_ptr);

                    let uav = s.heap_handle(e, k0, false, false, (11 | 0x1000, 0));
                    let undef = s.m.undef(i32t);
                    let mask1 = s.m.i8(1);
                    for (base, val) in [(k0, r_peer), (k64, r_self), (k128, r_after)] {
                        let idx = s.m.bin(e, Bin::Add, tid, base);
                        let off = s.m.bin(e, Bin::Shl, idx, k2);
                        s.op(
                            e,
                            "rawBufferStore.i32",
                            Attr::NoUnwind,
                            void,
                            140,
                            &[uav, off, undef, val, undef, undef, undef, mask1, k4],
                        );
                    }
                    s.m.terminate(e, Term::Ret);
                    let module_passes = passes & MODULE;
                    if module_passes != 0 {
                        s.m.optimise(module_passes);
                    }
                    let b_idx = crate::emit::census::KINDS
                        .iter()
                        .position(|&n| n == "barrier")
                        .unwrap();
                    let barriers_left = s.m.census().counts[b_idx] as usize;
                    let dxil = with_shader_opt(0, || s.finish());
                    (dxil, barriers_left)
                });
                validate_dxil(&dxil);
                let shader = HostShader {
                    code_table: Vec::new(),
                    stage: HwStage::Cs,
                    dxil,
                    user_data: Vec::new(),
                    samplers: Vec::new(),
                    static_samplers: Vec::new(),
                    root_cbvs: Vec::new(),
                    root_srvs: Vec::new(),
                    root_uavs: Vec::new(),
                    root_indexed_views: Vec::new(),
                };
                (shader, barriers_left)
            };

            let (w0, b_cnt0) = build_warp_rar_cs(0);
            let (wb, b_cntb) = build_warp_rar_cs(BARRIERS);
            let (wa, b_cnta) = build_warp_rar_cs(ALL);
            assert_eq!(b_cnt0, 5, "unoptimized fixture must have 5 barriers");
            assert_eq!(b_cntb, 4, "BARRIERS fixture must coalesce 5 -> 4 barriers");
            assert_eq!(b_cnta, 4, "ALL fixture must coalesce 5 -> 4 barriers");
            for (lbl, sh) in [("warp_0", &w0), ("warp_BARRIERS", &wb), ("warp_ALL", &wa)] {
                let (r, p) = warp.compute_pipeline(sh).expect("WARP compute_pipeline");
                let out = warp
                    .dispatch(
                        &r,
                        &p,
                        &Dispatch {
                            roots: vec![(0, Root::Constants(vec![0]))],
                            views: &[View::RawUav(192)],
                            samplers: &[],
                            groups: [1, 1, 1],
                        },
                    )
                    .expect("WARP dispatch");
                check_192(&out[0], lbl);
            }
        }

        #[test]
        #[ignore = "GPU benchmark: cargo test --release -p victory-shader --locked bench_dxil_opt_hw_gpu -- --ignored --nocapture"]
        fn bench_dxil_opt_hw_gpu() {
            let _one = crate::emit::valu_tests::ONE_AT_A_TIME
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let host = hw_host().expect("hardware SM 6.6 GPU required for GPU benchmark");

            let old_mask = DEAD | FOLD | REUSE | FACTS | LOADS | FIRST;
            let configs = [
                ("opt=0 (none)", 0u32),
                ("opt=old_bits (no LICM/BARRIERS)", old_mask),
                ("opt=DEFAULT (new)", DEFAULT),
            ];

            println!("\n=== Benchmark 1: Loop + LICM + FOLD + Select/ZExt (4096 groups x 64 threads, 256 iters) ===");
            let loop_consts = [17u32, 256, 5, 0.5f32.to_bits()];
            let mut ref_out = None;
            for (label, mask) in configs {
                let (shader, insts, loop_body, compile_t) = build_loop_licm_fold_cs(mask, 256);
                validate_dxil(&shader.dxil);
                let (out, gpu_us) = dispatch_timed(
                    &host,
                    &shader,
                    &loop_consts,
                    4096 * 64,
                    0,
                    [4096, 1, 1],
                    5,
                    25,
                )
                .unwrap();
                match &ref_out {
                    None => ref_out = Some(out),
                    Some(r) => assert_eq!(&out, r, "parity failed for {label}"),
                }
                println!(
                    "{label:<32} | insts={insts:4} (loop={loop_body:2}) | dxil={:5} B | build={:7.1} us | gpu_median={:8.2} us ({:.3} ms)",
                    shader.dxil.len(),
                    compile_t.as_secs_f64() * 1e6,
                    gpu_us,
                    gpu_us / 1e3,
                );
            }

            println!("\n=== Benchmark 2: LDS Forwarding + Redundant Barriers (4096 groups x 64 threads, 128 iters) ===");
            let lds_consts = [13u32, 128, 0, 0];
            let mut ref_out = None;
            for (label, mask) in configs {
                let (shader, insts, loop_body, compile_t) = build_lds_barrier_cs(mask);
                validate_dxil(&shader.dxil);
                let (out, gpu_us) = dispatch_timed(
                    &host,
                    &shader,
                    &lds_consts,
                    4096 * 64,
                    0,
                    [4096, 1, 1],
                    5,
                    25,
                )
                .unwrap();
                match &ref_out {
                    None => ref_out = Some(out),
                    Some(r) => assert_eq!(&out, r, "parity failed for {label}"),
                }
                println!(
                    "{label:<32} | insts={insts:4} (loop={loop_body:2}) | dxil={:5} B | build={:7.1} us | gpu_median={:8.2} us ({:.3} ms)",
                    shader.dxil.len(),
                    compile_t.as_secs_f64() * 1e6,
                    gpu_us,
                    gpu_us / 1e3,
                );
            }

            println!("\n=== Benchmark 3: Real GFX10 Translated Compute Loop (8192 groups x 32 threads, 512 iters) ===");
            let gfx_consts = [11u32, 512, 0, 0];
            let mut ref_out = None;
            for (label, mask) in configs {
                let (shader, compile_t) = build_gfx10_loop_cs(mask);
                let insts = crate::emit::census::take(&shader.dxil).map(|c| c.counts[0]);
                validate_dxil(&shader.dxil);
                let (out, gpu_us) = dispatch_timed(
                    &host,
                    &shader,
                    &gfx_consts,
                    8192 * 32,
                    0,
                    [8192, 1, 1],
                    5,
                    25,
                )
                .unwrap();
                match &ref_out {
                    None => ref_out = Some(out),
                    Some(r) => assert_eq!(&out, r, "parity failed for {label}"),
                }
                println!(
                    "{label:<32} | insts={insts:?} | dxil={:5} B | translate={:7.1} us | gpu_median={:8.2} us ({:.3} ms)",
                    shader.dxil.len(),
                    compile_t.as_secs_f64() * 1e6,
                    gpu_us,
                    gpu_us / 1e3,
                );
            }

            println!("\n=== Benchmark 4: Real GFX10 Waterfall Compute Shader (4096 groups x 32 threads) ===");
            let wf_words = crate::resource::tests::WATERFALL_JOINED_BUFFER_WAVE32;
            let table = |user_data: u8| RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data,
                slot: user_data,
            };
            let range = |kind, table_offset_dwords, dwords, stride, user_data| UsedResource {
                kind,
                root: RootType::Table,
                table_offset_dwords,
                lower_bound: 0,
                stride,
                dwords,
                user_data,
                slot: user_data,
            };
            let wf_native = NativeProgram {
                stage: HwStage::Cs,
                wave64: false,
                vgprs: 32,
                layout: vec![table(0), table(1)],
                used: vec![
                    range(ResourceType::Srv, 0, 4, 4, 0),
                    range(ResourceType::Uav, 16, 4, 0, 0),
                    range(ResourceType::Sampler, 0, 4, 0, 1),
                ],
                io: StageIo::Cs(ComputeIo {
                    rsrc2: 2 << 1,
                    threads: [32, 1, 1],
                }),
                code: wf_words.iter().flat_map(|w| w.to_le_bytes()).collect(),
            };
            for (label, mask) in configs {
                let t0 = std::time::Instant::now();
                let lowered = with_shader_opt(mask, || {
                    let p = ir::build(&wf_native.code, wf_native.wave64, wf_native.vgprs).unwrap();
                    let st = structure::structure(&p).unwrap();
                    let res =
                        resource::track(&p, &wf_native.layout, wf_native.stage, Some(&st)).unwrap();
                    let io = io::raise(&p, &wf_native).unwrap();
                    lower::lower(&lower::Parts {
                        native: &wf_native,
                        p: &p,
                        st: &st,
                        io: &io,
                        res: &res,
                        inputs: Vec::new(),
                        outputs: Vec::new(),
                        prims: Vec::new(),
                        mesh_stride: 0,
                    })
                    .unwrap()
                });
                let compile_t = t0.elapsed();
                let insts = crate::emit::census::take(&lowered.dxil).map(|c| c.counts[0]);
                validate_dxil(&lowered.dxil);
                let wf_shader = HostShader {
                    code_table: Vec::new(),
                    stage: HwStage::Cs,
                    dxil: lowered.dxil,
                    user_data: lowered.user_data,
                    samplers: lowered.samplers,
                    static_samplers: Vec::new(),
                    root_cbvs: lowered.root_cbvs,
                    root_srvs: lowered.root_srvs,
                    root_uavs: lowered.root_uavs,
                    root_indexed_views: Vec::new(),
                };
                let (_, gpu_us) =
                    dispatch_timed(&host, &wf_shader, &[0; 4], 32, 2, [4096, 1, 1], 5, 25).unwrap();
                println!(
                    "{label:<32} | insts={insts:?} | dxil={:5} B | translate={:7.1} us | gpu_median={:8.2} us ({:.3} ms)",
                    wf_shader.dxil.len(),
                    compile_t.as_secs_f64() * 1e6,
                    gpu_us,
                    gpu_us / 1e3,
                );
            }
        }
    }

    #[test]
    fn guarded_demand_unwraps_chains_conjunctions_and_bitcast_selects() {
        // 1. Guarded float chain with narrowed conjunction guard + bitcast-through-select:
        //    g1 = (r0 != 0) & (r1 != 0)
        //    s1 = select(g1, bitcast(f1), old1)
        //    g2 = (r0 != 0) & ((r1 != 0) & (r2 != 0))
        //    cnd = select(vcc, bitcast(fadd(bitcast(s1), f2)), 0x3f800000)
        //    out = select(g2, bitcast(fmul(bitcast(cnd), f3)), old2)
        //    -> s1 unwraps through narrowed g2, paired bitcasts cancel, and
        //       bitcast(cnd) folds into a float select.
        let Kit {
            mut m,
            b,
            reads,
            writes,
            ..
        } = kit();
        let (i32t, f32t) = (m.int(32), m.float());
        let (z, k1, k2, k3, k4, k5, k6, k7) = (
            m.i32(0),
            m.i32(1),
            m.i32(2),
            m.i32(3),
            m.i32(4),
            m.i32(5),
            m.i32(6),
            m.i32(7),
        );
        let r0 = m.call(b, reads, vec![z, k1]);
        let r1 = m.call(b, reads, vec![z, k2]);
        let r2 = m.call(b, reads, vec![z, k3]);
        let old1 = m.call(b, reads, vec![z, k4]);
        let old2 = m.call(b, reads, vec![z, k5]);
        let x1 = m.call(b, reads, vec![z, k6]);
        let x2 = m.call(b, reads, vec![z, k7]);

        let c0 = m.cmp(b, pred::NE, r0, z);
        let c1 = m.cmp(b, pred::NE, r1, z);
        let c2 = m.cmp(b, pred::NE, r2, z);
        let vcc = m.cmp(b, pred::IUGT, x1, x2);
        let g1 = m.bin(b, Bin::And, c0, c1);
        let g2_tail = m.bin(b, Bin::And, c1, c2);
        let g2 = m.bin(b, Bin::And, c0, g2_tail);

        let f1 = m.cast(b, Cast::Bitcast, x1, f32t);
        let f2 = m.cast(b, Cast::Bitcast, x2, f32t);
        let f1_i = m.cast(b, Cast::Bitcast, f1, i32t);
        let s1 = m.select(b, g1, f1_i, old1);

        let s1_f = m.cast(b, Cast::Bitcast, s1, f32t);
        let sum = m.bin(b, Bin::Add, s1_f, f2);
        let sum_i = m.cast(b, Cast::Bitcast, sum, i32t);
        let one_f_bits = m.i32(1.0f32.to_bits());
        let cnd = m.select(b, vcc, sum_i, one_f_bits);
        let cnd_f = m.cast(b, Cast::Bitcast, cnd, f32t);
        let prod = m.bin(b, Bin::Mul, cnd_f, f2);
        let prod_i = m.cast(b, Cast::Bitcast, prod, i32t);
        let out = m.select(b, g2, prod_i, old2);

        m.call(b, writes, vec![out, z]);
        m.terminate(b, Term::Ret);

        m.optimise(FOLD | REUSE | DEAD);
        let selects: Vec<_> = m.blocks[b]
            .body
            .iter()
            .filter(|&&i| matches!(m.insts[i as usize].op, Op::Select(..)))
            .copied()
            .collect();
        let bitcasts = m.blocks[b]
            .body
            .iter()
            .filter(|&&i| matches!(m.insts[i as usize].op, Op::Cast(Cast::Bitcast, _)))
            .count();
        // Only the float `vcc` select and final `g2` select remain (`s1` is dead).
        assert_eq!(selects.len(), 2, "expected 2 selects, got {}", selects.len());
        assert!(
            selects.iter().any(|&i| m.insts[i as usize].ty == f32t),
            "bitcast(select(vcc, bitcast(sum), 0x3f800000)) should fold to f32 select"
        );
        // Only x1->f32, x2->f32, and final prod->i32 remain (no intermediate bitcasts).
        assert_eq!(bitcasts, 3, "expected 3 bitcasts, got {bitcasts}");
        m.write();
    }

    #[test]
    fn known_and_or_collapses_nested_selects() {
        let Kit {
            mut m,
            b,
            reads,
            writes,
            ..
        } = kit();
        let (z, k1, k2, k3, k4) = (m.i32(0), m.i32(1), m.i32(2), m.i32(3), m.i32(4));
        let r0 = m.call(b, reads, vec![z, k1]);
        let r1 = m.call(b, reads, vec![z, k2]);
        let a = m.call(b, reads, vec![z, k3]);
        let d = m.call(b, reads, vec![z, k4]);
        let c1 = m.cmp(b, pred::NE, r0, z);
        let c2 = m.cmp(b, pred::NE, r1, z);
        let both = m.bin(b, Bin::And, c1, c2);
        let either = m.bin(b, Bin::Or, c1, c2);

        let s_and_in = m.select(b, c2, a, d);
        let s_and = m.select(b, c1, s_and_in, d);
        let s_or_in = m.select(b, c2, a, d);
        let s_or = m.select(b, c1, a, s_or_in);
        // Keep `both` and `either` live before/around the selects as real shaders do.
        let i32t = m.int(32);
        let both_i = m.cast(b, Cast::ZExt, both, i32t);
        let either_i = m.cast(b, Cast::ZExt, either, i32t);
        let acc1 = m.bin(b, Bin::Add, s_and, both_i);
        let acc2 = m.bin(b, Bin::Add, s_or, either_i);
        let sum = m.bin(b, Bin::Add, acc1, acc2);
        m.call(b, writes, vec![sum, z]);
        m.terminate(b, Term::Ret);

        m.optimise(FOLD | REUSE | DEAD);
        let selects: Vec<_> = m.blocks[b]
            .body
            .iter()
            .filter(|&&i| matches!(m.insts[i as usize].op, Op::Select(..)))
            .copied()
            .collect();
        assert_eq!(selects.len(), 2, "nested selects should collapse via known And/Or");
        m.write();
    }

    #[test]
    fn guarded_demand_negative_controls_preserve_traps_lanes_reads_and_narrowed_false_arm() {
        let Kit {
            mut m,
            b,
            reads,
            writes,
            ..
        } = kit();
        let i32t = m.int(32);
        let fty = m.func_ty(i32t, vec![i32t, i32t]);
        m.ptr(fty);
        let wave_sum = m.function("dx.op.waveActiveAllOp.i32", fty, Some(Attr::NoUnwind), false);

        let (z, k1, k2, k3, k4) = (m.i32(0), m.i32(1), m.i32(2), m.i32(3), m.i32(4));
        let r0 = m.call(b, reads, vec![z, k1]);
        let r1 = m.call(b, reads, vec![z, k2]);
        let d = m.call(b, reads, vec![z, k3]);
        let old = m.call(b, reads, vec![z, k4]);
        let g1 = m.cmp(b, pred::NE, r0, z);
        let c2 = m.cmp(b, pred::NE, r1, z);
        let g2 = m.bin(b, Bin::And, g1, c2);

        // 1. Trapping integer UDiv: must NOT unwrap guarded divisor `select(g1, d, 1)`.
        let safe_div = m.select(b, g1, d, k1);
        let q = m.bin(b, Bin::UDiv, r1, safe_div);
        let out_div = m.select(b, g1, q, old);

        // 2. Cross-lane wave op: must NOT unwrap operand under `g1`.
        let lane_in = m.select(b, g1, d, z);
        let wsum = m.call(b, wave_sum, vec![k1, lane_in]);
        let out_wave = m.select(b, g1, wsum, old);

        // 3. Memory read (`Effect::Reads`): must NOT unwrap address/index under `g1`.
        let safe_idx = m.select(b, g1, d, k2);
        let loaded = m.call(b, reads, vec![safe_idx, k1]);
        let out_load = m.select(b, g1, loaded, old);

        // 4. False arm of narrowed guard `g2 = g1 & c2`: `g2 == false` does NOT
        //    imply `g1 == false`, so `select(g1, d, old)` in false arm MUST stay.
        let outer_g1 = m.select(b, g1, d, old);
        let out_narrow_f = m.select(b, g2, r1, outer_g1);

        let s1 = m.bin(b, Bin::Add, out_div, out_wave);
        let s2 = m.bin(b, Bin::Add, out_load, out_narrow_f);
        let total = m.bin(b, Bin::Add, s1, s2);
        m.call(b, writes, vec![total, z]);
        m.terminate(b, Term::Ret);

        m.optimise(FOLD | REUSE | DEAD);
        let selects = m.blocks[b]
            .body
            .iter()
            .filter(|&&i| matches!(m.insts[i as usize].op, Op::Select(..)))
            .count();
        // All 4 inner selects + all 4 outer selects = 8 selects must survive intact.
        assert_eq!(selects, 8, "all 8 negative-control selects must remain intact");
        m.write();
    }

    #[test]
    fn out_of_range_value_indices_do_not_panic() {
        let k = kit();
        assert_eq!(k.m.int_k(V::Const(u32::MAX)), None);
        assert_eq!(k.m.float_k(V::Const(u32::MAX)), None);
        assert_eq!(k.m.float_k(V::Inst(u32::MAX)), None);
        assert_eq!(k.m.int_bits(Ty(u32::MAX)), None);
    }

    #[test]
    fn simplify_cfg_coalesces_chains_dead_diamonds_and_unlocks_cross_block_opts() {
        // 1. Chain `entry -> b1 -> b2` with chained single-pred phis, duplicate
        //    shared loads, and adjacent barriers split across block boundaries:
        //    coalescing into `entry` must unlock both `LOADS` reuse and `BARRIERS`
        //    elimination on the next round.
        let mut k = kit();
        let i32t = k.m.int(32);
        let void = k.m.void();
        let arr = k.m.array(4, i32t);
        let lds = k.m.global("lds", arr, 3);
        let bty = k.m.func_ty(void, vec![i32t, i32t]);
        let barrier = k.m.function("dx.op.barrier", bty, Some(Attr::NoDuplicate), false);
        let (k0, k1, k9, k80) = (k.m.i32(0), k.m.i32(1), k.m.i32(9), k.m.i32(80));
        let (b1, b2) = (k.m.new_block(), k.m.new_block());

        let ptr0 = k.m.element(k.b, lds, k0);
        let ld0 = k.m.load(k.b, ptr0);
        k.m.call(k.b, barrier, vec![k80, k9]);
        k.m.terminate(k.b, Term::Br(b1));

        let p1 = k.m.phi(b1, i32t);
        k.m.set_phi(p1, vec![(ld0, k.b)]);
        // Adjacent barrier across the former `entry -> b1` boundary.
        k.m.call(b1, barrier, vec![k80, k9]);
        let ld1 = k.m.load(b1, ptr0);
        k.m.terminate(b1, Term::Br(b2));

        let p2 = k.m.phi(b2, i32t);
        k.m.set_phi(p2, vec![(p1, b1)]);
        // Duplicate shared load across the former `b1 -> b2` boundary.
        let ld2 = k.m.load(b2, ptr0);
        let sum = k.m.bin(b2, Bin::Add, p2, ld1);
        let sum2 = k.m.bin(b2, Bin::Add, sum, ld2);
        k.m.call(b2, k.writes, vec![sum2, k1]);
        k.m.terminate(b2, Term::Ret);

        k.m.optimise(FOLD | REUSE | LOADS | BARRIERS | DEAD);

        // All three blocks coalesced into `entry` alone.
        let reached = k.m.reached();
        assert_eq!(reached.iter().filter(|&&r| r).count(), 1);
        assert!(matches!(k.m.blocks[k.b].term, Some(Term::Ret)));
        // The two adjacent barriers across `entry -> b1` coalesced into one.
        let barrier_count = k.m.blocks[k.b]
            .body
            .iter()
            .filter(|&&id| {
                matches!(
                    k.m.insts[id as usize].op,
                    Op::Call(f, _) if k.m.funcs[f as usize].name == "dx.op.barrier"
                )
            })
            .count();
        assert_eq!(barrier_count, 1, "cross-block adjacent barrier must coalesce");
        // `ld1` and `ld2` (after the barrier) merged into a single load (`ld0` before + one after).
        let load_count = k.m.blocks[k.b]
            .body
            .iter()
            .filter(|&&id| matches!(k.m.insts[id as usize].op, Op::Load(_)))
            .count();
        assert_eq!(load_count, 2, "cross-block duplicate LDS load after barrier must reuse");
        k.m.write();

        // 2. Empty dead diamond (`CondBr(c, then, other)` where both arms become
        //    empty `Br(join)` and `join` has no phis) collapses completely into
        //    a single straight-line block.
        let Diamond {
            k: Kit { mut m, b, writes, .. },
            x,
            y,
            then,
            other,
            join,
            ..
        } = diamond();
        let dead_then = m.bin(then, Bin::Add, x, y);
        let _ = dead_then;
        let dead_other = m.bin(other, Bin::Xor, x, y);
        let _ = dead_other;
        let i32t = m.int(32);
        let p = m.phi(join, i32t);
        // Both sides bring the same value -> `merge` folds `p` -> `join` becomes phi-free.
        m.set_phi(p, vec![(x, then), (x, other)]);
        m.call(join, writes, vec![p, y]);
        m.optimise(ALL);
        let reached = m.reached();
        assert_eq!(reached.iter().filter(|&&r| r).count(), 1, "dead diamond must collapse to 1 block");
        assert!(matches!(m.blocks[b].term, Some(Term::Ret)));
        assert_eq!(stores(&m, b), [[x, y]]);
        m.write();

        // 3. Negative controls:
        //    (a) Multi-predecessor target with live phi is NOT absorbed or broken.
        //    (b) Self-loop (`loop_blk -> loop_blk`) is NOT falsely absorbed.
        //    (c) Degenerate dead phi cycle in a single-pred block does not hang.
        let mut k = kit();
        let i32t = k.m.int(32);
        let (k0, k1, k4) = (k.m.i32(0), k.m.i32(1), k.m.i32(4));
        let (head, pre, dead_cyc, exit) =
            (k.m.new_block(), k.m.new_block(), k.m.new_block(), k.m.new_block());
        k.m.terminate(k.b, Term::Br(head));
        let iv = k.m.phi(head, i32t);
        let next = k.m.bin(head, Bin::Add, iv, k1);
        let more = k.m.cmp(head, pred::IULT, next, k4);
        k.m.terminate(head, Term::CondBr(more, head, pre));
        k.m.set_phi(iv, vec![(k0, k.b), (next, head)]);
        // `pre -> Br(dead_cyc)` feeds a degenerate dead phi cycle; `simplify_cfg`
        // must refuse coalescing `dead_cyc` into `pre` without hanging.
        k.m.call(pre, k.writes, vec![next, k0]);
        k.m.terminate(pre, Term::Br(dead_cyc));
        let ca = k.m.phi(dead_cyc, i32t);
        let cb = k.m.phi(dead_cyc, i32t);
        k.m.set_phi(ca, vec![(cb, pre)]);
        k.m.set_phi(cb, vec![(ca, pre)]);
        k.m.call(dead_cyc, k.writes, vec![next, k1]);
        k.m.terminate(dead_cyc, Term::Br(exit));
        k.m.terminate(exit, Term::Ret);
        // Without DEAD first, `dead_cyc`'s self-referencing phi must block merging into `pre`.
        k.m.optimise(FOLD);
        assert!(matches!(k.m.blocks[pre].term, Some(Term::Br(t)) if t == dead_cyc));
        assert!(!k.m.blocks[dead_cyc].phis.is_empty());
        k.m.write();
        // With FULL passes (`ALL`), `drop_dead_insts` clears the dead cycle and
        // `pre -> dead_cyc -> exit` coalesces cleanly.
        k.m.optimise(ALL);
        assert!(matches!(k.m.blocks[pre].term, Some(Term::Ret)));
        assert_eq!(
            run(&k.m, &[0]),
            vec![
                ("dx.op.bufferStore.i32".into(), vec![4, 0]),
                ("dx.op.bufferStore.i32".into(), vec![4, 1]),
                ("ret".into(), vec![]),
            ]
        );
        k.m.write();
    }

    #[test]
    fn drop_dead_insts_prunes_unreachable_phi_arms_without_void_value_panic() {
        // V3.1f regression test: a reachable phi still listing an incoming edge
        // from an unreachable block (referencing an instruction defined only in
        // that unreachable block) must strip the unreachable edge BEFORE marking
        // live values so `Module::write()` never panics with "use of an unemitted value".
        let mut k = kit();
        let i32t = k.m.int(32);
        let (live_arm, dead_arm, join) = (k.m.new_block(), k.m.new_block(), k.m.new_block());
        let (k0, k1, k7) = (k.m.i32(0), k.m.i32(1), k.m.i32(7));
        let v_live = k.m.call(k.b, k.reads, vec![k0, k1]);
        // Branch unconditionally to `live_arm`, leaving `dead_arm` unreachable.
        k.m.terminate(k.b, Term::Br(live_arm));

        let a = k.m.bin(live_arm, Bin::Add, v_live, k1);
        k.m.terminate(live_arm, Term::Br(join));

        // Unreachable block defines an instruction referenced by `join`'s phi.
        let v_dead = k.m.bin(dead_arm, Bin::Xor, v_live, k7);
        k.m.terminate(dead_arm, Term::Br(join));

        let p = k.m.phi(join, i32t);
        k.m.set_phi(p, vec![(a, live_arm), (v_dead, dead_arm)]);
        k.m.call(join, k.writes, vec![p, k0]);
        k.m.terminate(join, Term::Ret);

        // Even with DEAD alone (without `prune`), `drop_dead_insts` must prune
        // the unreachable phi arm and emit valid bitcode without panicking.
        k.m.optimise(DEAD);
        let Op::Phi(inc) = &k.m.insts[match p {
            V::Inst(id) => id as usize,
            _ => unreachable!(),
        }]
        .op
        else {
            panic!("expected phi");
        };
        assert_eq!(inc, &[(a, live_arm)]);
        let bytes = k.m.write();
        assert!(!bytes.is_empty());
    }

    #[test]
    fn narrow_guarded_selects_skips_dead_select_sharing_operand_with_live_arm() {
        // Regression test for red smoke / explosions (#222, 6a17862db2c70793):
        // confirms VIctory's `simplify_guarded_uses` never corrupts a live arm
        // sharing a bitcasted select operand with a narrowed dead select.
        let Kit {
            mut m,
            b: entry,
            pure: _,
            reads,
            writes,
        } = kit();
        let f32t = m.float();
        let i32t = m.int(32);
        let zero_i = m.i32(0);
        let one_i = m.i32(1);
        let two_i = m.i32(2);
        let add_f = m.f32(1.5f32.to_bits());

        let cond_src = m.call(entry, reads, vec![zero_i, zero_i]);
        let new_val = m.call(entry, reads, vec![one_i, one_i]);
        let old_val = m.call(entry, reads, vec![two_i, two_i]);
        let cond = m.cmp(entry, pred::NE, cond_src, zero_i);

        let sel1_i = m.select(entry, cond, new_val, old_val);
        let v_f = m.cast(entry, Cast::Bitcast, sel1_i, f32t);
        let updated_f = m.bin(entry, Bin::Add, v_f, add_f);
        let mid_f = m.select(entry, cond, updated_f, v_f);
        let mid_i = m.cast(entry, Cast::Bitcast, mid_f, i32t);
        let outer_i = m.select(entry, cond, mid_i, zero_i);
        m.call(entry, writes, vec![outer_i, zero_i]);
        m.terminate(entry, Term::Ret);

        let cases = [
            [0u32, 2.0f32.to_bits(), 100.0f32.to_bits()],
            [1u32, 2.0f32.to_bits(), 100.0f32.to_bits()],
            [1u32, 0.25f32.to_bits(), 50.0f32.to_bits()],
        ];
        let expected: Vec<_> = cases.iter().map(|c| run(&m, c)[0].1[0]).collect();

        m.optimise(DEAD | FOLD | REUSE);

        for (case, want) in cases.iter().zip(expected) {
            assert_eq!(
                run(&m, case)[0].1[0],
                want,
                "dead inner select must not rewrite shared bitcast operand to false arm"
            );
        }
    }

    #[test]
    fn raw_load_mask_narrows_trailing_lanes_and_keeps_leading_ones() {
        // #142 RTX 50 white-cutscene regression test: trailing unused lanes are
        // trimmed, while leading unused lanes NEVER shift the base address.
        let mut s = crate::emit::shader::Shader::new(false);
        let b = s.entry;
        let h = s.root_srv_handle(3);
        let undef = s.m.undef(s.t.i32);
        let k4 = s.m.i32(4);
        let k32 = s.m.i32(32);
        let k64 = s.m.i32(64);
        let m15 = s.m.i8(15);

        let l0 = s.op(
            b,
            "rawBufferLoad.f32",
            Attr::ReadOnly,
            s.t.res_ret,
            139,
            &[h, k32, undef, m15, k4],
        );
        let e0 = s.m.extract(b, l0, 0);

        let l1 = s.op(
            b,
            "rawBufferLoad.f32",
            Attr::ReadOnly,
            s.t.res_ret,
            139,
            &[h, k64, undef, m15, k4],
        );
        let e1 = s.m.extract(b, l1, 2);

        let ptr0 = s.m.global("out0", s.t.f32, 3);
        let ptr1 = s.m.global("out1", s.t.f32, 3);
        s.m.store(b, ptr0, e0);
        s.m.store(b, ptr1, e1);
        s.m.terminate(b, Term::Ret);

        s.m.optimise(DEAD | FOLD | LOADS);

        let args0 = s.m.call_args_of(l0, "dx.op.rawBufferLoad.f32").unwrap();
        assert_eq!(s.m.int_k(args0[4]), Some((8, 1)));
        let args1 = s.m.call_args_of(l1, "dx.op.rawBufferLoad.f32").unwrap();
        assert_eq!(s.m.int_k(args1[2]), Some((32, 64)));
        assert_eq!(s.m.int_k(args1[4]), Some((8, 7)));
        assert!(matches!(s.m.op_of(e1), Some(Op::Extract(src, 2)) if *src == l1));
    }

    #[test]
    fn heap_index_kinds_keeps_uniform_and_nonuniform_indices_separate() {
        // #1723 RDNA4 guard: identical index expressions feeding uniform vs
        // non-uniform `createHandleFromHeap` must NOT be merged by CSE.
        let mut s = crate::emit::shader::Shader::new(false);
        let b = s.entry;
        let ptr = s.m.global("idx", s.t.i32, 3);
        let raw = s.m.load(b, ptr);
        let k5 = s.m.i32(5);
        let idx_u = s.m.bin(b, Bin::Add, raw, k5);
        let idx_nu = s.m.bin(b, Bin::Add, raw, k5);
        let h_ty = s.m.func_ty(s.t.handle, vec![s.t.i32, s.t.i32, s.t.i1, s.t.i1]);
        let heap = s.m.function("dx.op.createHandleFromHeap", h_ty, Some(Attr::ReadNone), false);
        let k218 = s.m.i32(218);
        let k0 = s.m.i32(0);
        let k4 = s.m.i32(4);
        let m1 = s.m.i8(1);
        let undef = s.m.undef(s.t.i32);
        let f_false = s.m.bool(false);
        let f_true = s.m.bool(true);
        let dims_ty = s.m.named_struct("dx.types.Dimensions", vec![s.t.i32; 4]);
        let res_i32 = s.m.named_struct("dx.types.ResRet.i32", vec![s.t.i32; 5]);
        let hu = s.m.call(b, heap, vec![k218, idx_u, f_false, f_false]);
        let hnu = s.m.call(b, heap, vec![k218, idx_nu, f_false, f_true]);
        let dims = s.op(b, "getDimensions", Attr::ReadOnly, dims_ty, 72, &[hnu, k0]);
        let w = s.m.extract(b, dims, 0);
        let ld = s.op(
            b,
            "rawBufferLoad.i32",
            Attr::ReadOnly,
            res_i32,
            139,
            &[hu, w, undef, m1, k4],
        );
        let v = s.m.extract(b, ld, 0);
        s.m.store(b, ptr, v);
        s.m.terminate(b, Term::Ret);

        s.m.optimise(DEAD | FOLD | REUSE);

        let args_u = s.m.call_args_of(hu, "dx.op.createHandleFromHeap").unwrap();
        let args_nu = s.m.call_args_of(hnu, "dx.op.createHandleFromHeap").unwrap();
        assert_ne!(
            args_u[1], args_nu[1],
            "uniform and non-uniform heap handle indices must remain distinct (#1723)"
        );
    }

    #[test]
    fn int_range_folds_clamps_overflow_alignment_and_casts() {
        let mut s = crate::emit::shader::Shader::new(false);
        let b = s.entry;
        let ptr = s.m.global("val", s.t.i32, 3);
        let x = s.m.load(b, ptr);
        let k255 = s.m.i32(255);
        let k1000 = s.m.i32(1000);
        let k4 = s.m.i32(4);
        let k2 = s.m.i32(2);
        let k_align = s.m.i32(!3u32);

        // `x & 255` has unsigned_max 255 <= 1000 -> `umin(small, 1000)` folds to `small`.
        let small = s.m.bin(b, Bin::And, x, k255);
        let clamped = s.op(b, "binary.i32", Attr::ReadNone, s.t.i32, 40, &[small, k1000]);

        // `(small << 2) + 4` cannot wrap -> `IULT(sum, shifted)` folds to `false`,
        // and `sum & !3` folds to `sum`.
        let shifted = s.m.bin(b, Bin::Shl, clamped, k2);
        let sum = s.m.bin(b, Bin::Add, shifted, k4);
        let ovf = s.m.cmp(b, pred::IULT, sum, shifted);
        let aligned = s.m.bin(b, Bin::And, sum, k_align);
        let out = s.m.select(b, ovf, k1000, aligned);

        // `trunc(zext(x: i8 -> i32) -> i16)` -> `zext(x: i8 -> i16)`.
        let i8t = s.m.int(8);
        let i16t = s.m.int(16);
        let narrow = s.m.cast(b, Cast::Trunc, out, i8t);
        let wide = s.m.cast(b, Cast::ZExt, narrow, s.t.i32);
        let mid = s.m.cast(b, Cast::Trunc, wide, i16t);
        let back = s.m.cast(b, Cast::ZExt, mid, s.t.i32);

        s.m.store(b, ptr, back);
        s.m.terminate(b, Term::Ret);

        s.m.optimise(DEAD | FOLD | INT_RANGE);

        assert!(
            !s.m.blocks[b]
                .body
                .iter()
                .any(|&id| matches!(&s.m.insts[id as usize].op, Op::Call(f, _) if s.m.funcs[*f as usize].name == "dx.op.binary.i32")),
            "redundant umin should fold away"
        );
        assert!(
            !s.m.blocks[b]
                .body
                .iter()
                .any(|&id| matches!(s.m.insts[id as usize].op, Op::Select(..))),
            "non-wrapping overflow guard select should fold away"
        );
        assert_eq!(
            s.m.blocks[b]
                .body
                .iter()
                .filter(|&&id| matches!(s.m.insts[id as usize].op, Op::Bin(Bin::And, ..)))
                .count(),
            1,
            "alignment mask on aligned sum should fold away, leaving only `& 255`"
        );
        assert!(matches!(s.m.op_of(mid), Some(Op::Cast(Cast::ZExt, src)) if *src == narrow));
    }

    #[test]
    fn idioms_fold_bitfield_extract_countbits_float_joins_and_quad_derivatives() {
        // 1. `(x >> 4) & 0x3F` -> `Ubfe(6, 4, x)` and `(x << 8) ashr 24` -> `Ibfe(8, 16, x)`.
        let mut s = crate::emit::shader::Shader::new(false);
        let b = s.entry;
        let ptr = s.m.global("v", s.t.i32, 3);
        let x = s.m.load(b, ptr);
        let k4 = s.m.i32(4);
        let k63 = s.m.i32(63);
        let k8 = s.m.i32(8);
        let k24 = s.m.i32(24);
        let shr = s.m.bin(b, Bin::LShr, x, k4);
        let u = s.m.bin(b, Bin::And, shr, k63);
        let shl = s.m.bin(b, Bin::Shl, x, k8);
        let sg = s.m.bin(b, Bin::AShr, shl, k24);
        let sum = s.m.bin(b, Bin::Add, u, sg);

        // 2. Float phi retyping across a diamond (which single-block `simplify`
        //    cannot fold): `bitcast(phi [bitcast(f1), left], [bitcast(f2), right] -> f32)`.
        let fptr = s.m.global("f", s.t.f32, 3);
        let f1 = s.m.load(b, fptr);
        let f2 = s.m.f32(2.5f32.to_bits());
        let i1 = s.m.cast(b, Cast::Bitcast, f1, s.t.i32);
        let i2 = s.m.cast(b, Cast::Bitcast, f2, s.t.i32);
        let cond = s.m.cmp(b, pred::NE, sum, k4);
        let (left, right, join) = (s.m.new_block(), s.m.new_block(), s.m.new_block());
        s.m.terminate(b, Term::CondBr(cond, left, right));
        // Side-effecting markers keep the diamond blocks live through `simplify_cfg`.
        let mark_ptr = s.m.global("mark", s.t.i32, 3);
        s.m.store(left, mark_ptr, k4);
        s.m.terminate(left, Term::Br(join));
        s.m.store(right, mark_ptr, k8);
        s.m.terminate(right, Term::Br(join));
        let phi_i = s.m.phi(join, s.t.i32);
        s.m.set_phi(phi_i, vec![(i1, left), (i2, right)]);
        let phi_f = s.m.cast(join, Cast::Bitcast, phi_i, s.t.f32);

        // 3. Quad derivative folding in a whole-quad pixel block.
        s.m.mark_whole_quad(join);
        let k1 = s.m.i32(1);
        let k0 = s.m.i32(0);
        let q1 = s.op(join, "quadReadLaneAt.i32", Attr::NoUnwind, s.t.i32, 122, &[x, k1]);
        let q0 = s.op(join, "quadReadLaneAt.i32", Attr::NoUnwind, s.t.i32, 122, &[x, k0]);
        let q1f = s.m.cast(join, Cast::Bitcast, q1, s.t.f32);
        let q0f = s.m.cast(join, Cast::Bitcast, q0, s.t.f32);
        let diff = s.m.bin(join, Bin::Sub, q1f, q0f);
        let total = s.m.bin(join, Bin::Add, phi_f, diff);
        s.m.store(join, fptr, total);
        s.m.terminate(join, Term::Ret);

        s.m.optimise(DEAD | FOLD | IDIOMS);

        let has_ubfe = s.m.blocks[b].body.iter().any(|&id| {
            matches!(
                s.m.call_args_of(V::Inst(id), "dx.op.tertiary.i32"),
                Some([op, w, off, src])
                    if s.m.int_value(*op) == Some(52)
                        && s.m.int_value(*w) == Some(6)
                        && s.m.int_value(*off) == Some(4)
                        && *src == x
            )
        });
        let has_ibfe = s.m.blocks[b].body.iter().any(|&id| {
            matches!(
                s.m.call_args_of(V::Inst(id), "dx.op.tertiary.i32"),
                Some([op, w, off, src])
                    if s.m.int_value(*op) == Some(51)
                        && s.m.int_value(*w) == Some(8)
                        && s.m.int_value(*off) == Some(16)
                        && *src == x
            )
        });
        assert!(has_ubfe, "expected Ubfe(6, 4, x)");
        assert!(has_ibfe, "expected Ibfe(8, 16, x)");
        assert_eq!(
            s.m.type_of(phi_i),
            s.t.f32,
            "float-only i32 phi should retype to f32"
        );
        let has_deriv = s.m.blocks[join].body.iter().any(|&id| {
            matches!(
                s.m.call_args_of(V::Inst(id), "dx.op.unary.f32"),
                Some([op, _]) if s.m.int_value(*op) == Some(85)
            )
        });
        assert!(has_deriv, "expected quad difference to fold to derivFineX (85)");
    }

    #[test]
    fn coalesce_raw_loads_merges_aligned_runs_and_rejects_wrapping_or_unaligned() {
        let mut s = crate::emit::shader::Shader::new(false);
        let b = s.entry;
        let h = s.root_srv_handle(3);
        let undef = s.m.undef(s.t.i32);
        let k4 = s.m.i32(4);
        let m1 = s.m.i8(1);
        let ptr = s.m.global("in", s.t.i32, 3);
        let fptr0 = s.m.global("out0", s.t.f32, 3);
        let fptr1 = s.m.global("out1", s.t.f32, 3);
        let fptr2 = s.m.global("out2", s.t.f32, 3);
        let raw_idx = s.m.load(b, ptr);

        // 1. Bounded non-wrapping base + {0, 4, 8, 12} -> coalesces to 1 load (mask 15).
        let k_mask = s.m.i32(0xFFFC);
        let bounded_base = s.m.bin(b, Bin::And, raw_idx, k_mask);
        let mut sum = s.m.f32(0);
        for off in [0u32, 4, 8, 12] {
            let addr = if off == 0 {
                bounded_base
            } else {
                let koff = s.m.i32(off);
                s.m.bin(b, Bin::Add, bounded_base, koff)
            };
            let ld = s.op(
                b,
                "rawBufferLoad.f32",
                Attr::ReadOnly,
                s.t.res_ret,
                139,
                &[h, addr, undef, m1, k4],
            );
            let lane = s.m.extract(b, ld, 0);
            sum = s.m.bin(b, Bin::Add, sum, lane);
        }
        s.m.store(b, fptr0, sum);

        // 2. Unaligned constant offsets (+0 and +5): must NOT coalesce into lane 1!
        let k100 = s.m.i32(100);
        let k105 = s.m.i32(105);
        let l_u0 = s.op(
            b,
            "rawBufferLoad.f32",
            Attr::ReadOnly,
            s.t.res_ret,
            139,
            &[h, k100, undef, m1, k4],
        );
        let l_u5 = s.op(
            b,
            "rawBufferLoad.f32",
            Attr::ReadOnly,
            s.t.res_ret,
            139,
            &[h, k105, undef, m1, k4],
        );
        let e_u0 = s.m.extract(b, l_u0, 0);
        let e_u5 = s.m.extract(b, l_u5, 0);
        let u_sum = s.m.bin(b, Bin::Add, e_u0, e_u5);
        s.m.store(b, fptr1, u_sum);

        // 3. Potentially wrapping base (`raw_idx` unbounded) + 4: must NOT coalesce!
        let wrap_p4 = s.m.bin(b, Bin::Add, raw_idx, k4);
        let l_w0 = s.op(
            b,
            "rawBufferLoad.f32",
            Attr::ReadOnly,
            s.t.res_ret,
            139,
            &[h, raw_idx, undef, m1, k4],
        );
        let l_w4 = s.op(
            b,
            "rawBufferLoad.f32",
            Attr::ReadOnly,
            s.t.res_ret,
            139,
            &[h, wrap_p4, undef, m1, k4],
        );
        let e_w0 = s.m.extract(b, l_w0, 0);
        let e_w4 = s.m.extract(b, l_w4, 0);
        let w_sum = s.m.bin(b, Bin::Add, e_w0, e_w4);
        s.m.store(b, fptr2, w_sum);
        s.m.terminate(b, Term::Ret);

        s.m.optimise(DEAD | FOLD | LOADS);

        let loads: Vec<V> = s.m.blocks[b]
            .body
            .iter()
            .copied()
            .filter(|&id| s.m.call_args_of(V::Inst(id), "dx.op.rawBufferLoad.f32").is_some())
            .map(V::Inst)
            .collect();
        // 1 coalesced 4-lane load + 2 unaligned + 2 potentially-wrapping = 5 loads.
        assert_eq!(loads.len(), 5);
        let wide_args = s.m.call_args_of(loads[0], "dx.op.rawBufferLoad.f32").unwrap();
        assert_eq!(s.m.int_k(wide_args[4]), Some((8, 15)));
    }

    #[test]
    fn shared_sibling_heap_handles_hoist_to_lca() {
        let Diamond {
            k:
                Kit {
                    mut m,
                    b: entry,
                    pure,
                    reads: _,
                    writes,
                },
            x: base,
            y: _,
            c: _,
            then: left,
            other: right,
            join: _,
        } = diamond();
        let i1t = m.int(1);
        let i32t = m.int(32);
        let props_ty = m.named_struct("dx.types.ResourceProperties", vec![i32t, i32t]);
        let heap_ty = m.func_ty(i32t, vec![i32t, i32t, i1t, i1t]);
        let heap = m.function("dx.op.createHandleFromHeap", heap_ty, Some(Attr::ReadNone), false);
        let ann_ty = m.func_ty(i32t, vec![i32t, i32t, props_ty]);
        let ann = m.function("dx.op.annotateHandle", ann_ty, Some(Attr::ReadNone), false);
        let (k11, k0, k448, k5, k40, k999999, k218, k216) = (
            m.i32(11),
            m.i32(0),
            m.i32(448),
            m.i32(5),
            m.i32(40),
            m.i32(999999),
            m.i32(218),
            m.i32(216),
        );
        let f_false = m.bool(false);
        let props = m.aggregate(props_ty, &[k11, k0]);

        for b in [left, right] {
            let sum = m.bin(b, Bin::Add, base, k448);
            let idx = m.bin(b, Bin::LShr, sum, k5);
            let clamped = m.call(b, pure, vec![k40, idx, k999999]);
            let h = m.call(b, heap, vec![k218, clamped, f_false, f_false]);
            let ah = m.call(b, ann, vec![k216, h, props]);
            let bk = m.i32(b as u32);
            m.call(b, writes, vec![ah, bk]);
        }

        m.optimise(ALL);
        let count_in = |blk: usize, op_name: &str| {
            m.blocks[blk]
                .body
                .iter()
                .filter(|&&id| match &m.insts[id as usize].op {
                    Op::Call(f, _) => m.funcs[*f as usize].name == op_name,
                    _ => false,
                })
                .count()
        };
        assert_eq!(count_in(entry, "dx.op.createHandleFromHeap"), 1);
        assert_eq!(count_in(entry, "dx.op.annotateHandle"), 1);
        assert_eq!(count_in(left, "dx.op.createHandleFromHeap"), 0);
        assert_eq!(count_in(right, "dx.op.createHandleFromHeap"), 0);
    }

    #[test]
    fn select_trees_collapse_and_factor_common_guards() {
        let mut m = Module::default();
        let b = m.new_block();
        let i1t = m.int(1);
        let ptr = m.global("in", i1t, 3);
        let [c1, c2, c3, d, x, y] = std::array::from_fn(|_| m.load(b, ptr));
        let fls = m.bool(false);

        let a1 = m.select(b, c1, fls, x);
        let a2 = m.select(b, c2, a1, x);
        let a3 = m.select(b, c3, a2, x);
        let b1 = m.select(b, c1, fls, y);
        let b2 = m.select(b, c2, b1, y);
        let b3 = m.select(b, c3, b2, y);
        let out = m.select(b, d, a3, b3);
        m.store(b, ptr, out);
        m.terminate(b, Term::Ret);

        m.optimise(DEAD | FOLD | REUSE);

        let select_count = m.blocks[b]
            .body
            .iter()
            .filter(|&&id| matches!(m.insts[id as usize].op, Op::Select(..)))
            .count();
        assert_eq!(
            select_count, 2,
            "7 nested duplicated selects should collapse to 2"
        );
    }

    #[test]
    fn uniform_wave_reads_fold_and_get_dimensions_keeps_nonuniform_and_block_split() {
        let mut s = crate::emit::shader::Shader::new(false);
        let entry = s.entry;
        let cont = s.m.new_block();
        let k0 = s.m.i32(0);
        let k5 = s.m.i32(5);
        let gid = s.op(entry, "groupId.i32", Attr::ReadNone, s.t.i32, 94, &[k0]);
        let scaled = s.m.bin(entry, Bin::Shl, gid, k5);
        let rlf = s.op(
            entry,
            "waveReadLaneFirst.i32",
            Attr::NoUnwind,
            s.t.i32,
            118,
            &[scaled],
        );
        let h_ty = s.m.func_ty(s.t.handle, vec![s.t.i32, s.t.i32, s.t.i1, s.t.i1]);
        let heap = s.m.function("dx.op.createHandleFromHeap", h_ty, Some(Attr::ReadNone), false);
        let k218 = s.m.i32(218);
        let f_false = s.m.bool(false);
        let f_true = s.m.bool(true);
        let dims_ty = s.m.named_struct("dx.types.Dimensions", vec![s.t.i32; 4]);
        let h_dims = s.m.call(entry, heap, vec![k218, rlf, f_false, f_true]);
        let dims = s.op(entry, "getDimensions", Attr::ReadOnly, dims_ty, 72, &[h_dims, k0]);
        s.m.terminate(entry, Term::Br(cont));

        let w = s.m.extract(cont, dims, 0);
        let out_ptr = s.m.global("out", s.t.i32, 3);
        s.m.store(cont, out_ptr, w);
        s.m.terminate(cont, Term::Ret);

        s.m.optimise(DEFAULT);

        assert!(
            !s.m.blocks[entry]
                .body
                .iter()
                .any(|&id| s.m.call_args_of(V::Inst(id), "dx.op.waveReadLaneFirst.i32").is_some()),
            "uniform waveReadLaneFirst must fold away"
        );
        let args = s.m.call_args_of(h_dims, "dx.op.createHandleFromHeap").unwrap();
        assert_eq!(
            s.m.int_k(args[3]),
            Some((1, 1)),
            "getDimensions handle must keep nonUniformIndex = true"
        );
        assert!(
            matches!(s.m.blocks[entry].term, Some(Term::Br(dst)) if dst == cont),
            "RDNA4 getDimensions block split must be preserved by simplify_cfg"
        );
    }

    #[test]
    fn guarded_facts_two_polar_preserves_false_and_true_arms() {
        use super::super::super::shader::Shader;
        let mut s = Shader::new(false);
        s.threads = Some([32, 1, 1]);
        let b = s.entry;
        let ptr = s.m.global("g", s.t.i32, 3);
        let x = s.m.load(b, ptr);
        let y = s.m.load(b, ptr);
        let z = s.m.load(b, ptr);
        let k0 = s.m.i32(0);
        let k1 = s.m.i32(1);
        let k2 = s.m.i32(2);
        let c1 = s.m.cmp(b, pred::EQ, x, k0);
        let c2 = s.m.cmp(b, pred::EQ, y, k1);
        let c1_or_c2 = s.m.bin(b, Bin::Or, c1, c2);
        // Inner select on c2; when outer c1_or_c2 is false, BOTH c1 and c2 are false!
        let inner = s.m.select(b, c2, y, z);
        let outer = s.m.select(b, c1_or_c2, k2, inner);
        s.m.store(b, ptr, outer);
        s.m.terminate(b, Term::Ret);

        s.m.optimise(FOLD | DEAD);
        assert_eq!(
            s.m.select_operands(outer),
            Some((c1_or_c2, k2, z)),
            "false arm of `select(c1 | c2, _, select(c2, y, z))` must unwrap `inner` to `z`"
        );
    }

    #[test]
    fn collapse_invariant_wave_waterfalls_positive_and_negative() {
        use super::super::super::shader::Shader;
        fn build_waterfall(bound: u32, payload_writes: bool) -> Shader {
            let mut s = Shader::new(false);
            s.threads = Some([64, 1, 1]);
            let pre = s.entry;
            let hdr = s.m.new_block();
            let exit = s.m.new_block();
            let ptr = s.m.global("buf", s.t.i32, 3);
            let k0 = s.m.i32(0);
            let k1 = s.m.i32(1);
            let k_bound = s.m.i32(bound);
            let lane_key = s.op(pre, "threadId.i32", Attr::ReadNone, s.t.i32, 93, &[k0]);
            let lane_val = s.m.load(pre, ptr);
            s.m.terminate(pre, Term::Br(hdr));

            let i_phi = s.m.phi(hdr, s.t.i32);
            let acc_phi = s.m.phi(hdr, s.t.i32);
            let first_key = s.op(hdr, "waveReadLaneFirst.i32", Attr::NoUnwind, s.t.i32, 118, &[lane_key]);
            let matched = s.m.cmp(hdr, pred::EQ, first_key, lane_key);
            let computed = s.m.bin(hdr, Bin::Add, lane_val, k1);
            if payload_writes {
                s.m.store(hdr, ptr, computed);
            }
            let acc_next = s.m.select(hdr, matched, computed, acc_phi);
            let i_next = s.m.bin(hdr, Bin::Add, i_phi, k1);
            let k_true = s.m.bool(true);
            let not_matched = s.m.bin(hdr, Bin::Xor, matched, k_true);
            let in_bounds = s.m.cmp(hdr, pred::IULT, i_next, k_bound);
            let cont = s.m.bin(hdr, Bin::And, not_matched, in_bounds);
            s.m.terminate(hdr, Term::CondBr(cont, hdr, exit));
            s.m.set_phi(i_phi, vec![(k0, pre), (i_next, hdr)]);
            s.m.set_phi(acc_phi, vec![(k0, pre), (acc_next, hdr)]);

            s.m.store(exit, ptr, acc_next);
            s.m.terminate(exit, Term::Ret);
            s
        }

        // Positive: bound >= 64 and pure invariant payload collapses the loop.
        let mut ok = build_waterfall(64, false);
        assert!(ok.m.collapse_invariant_wave_waterfalls());
        ok.m.drop_dead();
        assert!(
            !ok.m
                .blocks
                .iter()
                .flat_map(|b| &b.body)
                .any(|&idx| ok.m.wave_rlf_arg(V::Inst(idx)).is_some()),
            "collapsed waterfall must eliminate waveReadLaneFirst loop"
        );

        // Negative 1: bound < 64 must NOT collapse.
        let mut short = build_waterfall(32, false);
        assert!(!short.m.collapse_invariant_wave_waterfalls());

        // Negative 2: side-effecting store in loop header must NOT collapse.
        let mut impure = build_waterfall(64, true);
        assert!(!impure.m.collapse_invariant_wave_waterfalls());
    }

    #[test]
    fn contract_non_strict_fmad_skips_strict_outputs_and_contracts_shading() {
        use super::super::super::shader::Shader;
        let mut s = Shader::new(false);
        let b = s.entry;
        let ptr = s.m.global("in", s.t.f32, 3);
        let a = s.m.load(b, ptr);
        let bb = s.m.load(b, ptr);
        let cc = s.m.load(b, ptr);
        // Output 0 (strict SV_Position): must remain unfused fmul + fadd.
        let pos_mul = s.m.bin(b, Bin::Mul, a, bb);
        let pos_add = s.m.bin(b, Bin::Add, pos_mul, cc);
        let k0 = s.m.i32(0);
        let k0_i8 = s.m.i8(0);
        s.op(b, "storeOutput.f32", Attr::NoUnwind, s.t.void, 5, &[k0, k0, k0_i8, pos_add]);
        // Output 1 (non-strict shading): single-use fmul + fadd contracts to FMad.
        let sh_mul = s.m.bin(b, Bin::Mul, a, cc);
        let sh_add = s.m.bin(b, Bin::Add, sh_mul, bb);
        let k1 = s.m.i32(1);
        s.op(b, "storeOutput.f32", Attr::NoUnwind, s.t.void, 5, &[k1, k0, k0_i8, sh_add]);
        s.m.terminate(b, Term::Ret);

        s.m.set_strict_outputs(vec![0]);
        s.m.set_allow_fmad_contract(true);
        s.m.optimise(FOLD | DEAD);

        let V::Inst(pa) = pos_add else { unreachable!() };
        let V::Inst(sa) = sh_add else { unreachable!() };
        assert!(
            matches!(s.m.insts[pa as usize].op, Op::Bin(Bin::Add, ..)),
            "strict SV_Position output must stay unfused"
        );
        assert!(
            s.m.call_args_of(V::Inst(sa), "dx.op.tertiary.f32")
                .is_some_and(|args| s.m.int_k(args[0]) == Some((32, 46))),
            "non-strict shading fmul+fadd must contract to FMad"
        );
    }
}
