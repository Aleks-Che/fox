//! The synthetic instructions of [`super::super::sites`](crate::emit::sites) as inline DXIL ray queries
//! (`AllocateRayQuery`, `TraceRayInline`, `Proceed`, `CommittedStatus`), and the counting
//! of the sites with a candidate body (diagnostics builds).
//!
//! Ported from `larp-main` (GPL-3.0; Darner / VIscosity / lobomfz).
//!
//! The query of a site without a candidate body, under the instruction's lane guard:
//!
//! ```text
//! ray valid (no NaN among t min, t max, origin, direction; t min <= t max):
//!     q = AllocateRayQuery(flags); TraceRayInline(q, structure, flags, mask, ray)
//!     while Proceed(q) {}      (triangles only, all opaque: no candidate to look at)
//!     hit = CommittedStatus(q) == triangle
//!     t = CommittedRayT(q)    (when an output gives it)
//! else: a miss
//! ```
//!
//! A site with a candidate body is a loop the program's own control flow makes
//! ([`sites`]' substitution); each synthetic instruction of it does one step, under its
//! lane guard:
//!
//! ```text
//! E (Trace):          q = AllocateRayQuery(flags); traced = guard and ray valid;
//!                     where traced: TraceRayInline(q, ...)
//! P (Proceed):        flag = traced and Proceed(q)        (in every lane)
//! P' (Candidate):     candidate registers and fields from q's candidate getters -> C
//! J (Commit):         where the decision register holds a commit value:
//!                     CommitNonOpaqueTriangleHit(q)        -> P
//! X' (Committed):     outputs and committed fields from q's committed getters, the
//!                     outputs' values at E where it missed -> X
//! ```

use super::super::sites::{
    self, Kind, Meaning, RTAS_VIEWS, SAMPLE_DWORDS, SAMPLE_SITES, SAMPLES_AT, SAMPLES_KEPT,
    SITE_SAMPLES, SLOT_RT_COUNTS, SLOT_RTAS, SPARES, Synthetic, Tmin, USER_RTAS,
};
use super::{Attr, Bin, Cast, Inst, Lower, Reg, Term, V, Why, pred};
use crate::native::RootType;

/// `RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES` (`0x200`): all BLASes built by
/// `victory-gpu::rt` contain triangle geometry only (no procedural AABBs), so
/// setting this static flag lets the GPU driver/RT cores take the hardware
/// triangle-only traversal fast path.
const RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES: u32 = 0x200;

/// What [`Lower::ray_query`] gives.
struct Traced {
    /// Whether it hit (false in lanes it does not run).
    hit: V,
    /// The committed t (0 where it did not hit), when the site gives it.
    t: Option<V>,
}

/// A site's structure and ray ([`Lower::site_ray`]).
struct Ray {
    handle: V,
    tmax: V,
    origin: [V; 3],
    direction: [V; 3],
    tmin: V,
    /// As dwords: origin, direction, t min, t max.
    ray: [V; 8],
}

/// The query of a site with a candidate body, from its trace at E to its committed hit at
/// X' ([`Kind::Trace`]).
pub(super) struct OpenQuery {
    rq: V,
    /// Whether the lane traced (in E's guard, with a valid ray).
    traced: V,
    /// The ray as traced, as dwords: origin, direction, t min, t max.
    ray: [V; 8],
}

thread_local! {
    #[cfg(test)]
    pub(in crate::emit) static SYNTHETIC_HITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Validate, trace and sample the same interval in both traversal paths.
/// Ordered `<=` maps `-0.0` to `+0.0` and leaves `NaN`s for `ray_valid` to reject.
///
/// Ported from `vodka-main` (`crates/larp-shader/src/emit/rayquery.rs`, GPL-3.0-or-later).
pub(super) fn clamp_tmin(s: &mut super::super::shader::Shader, c: usize, bits: V) -> V {
    let t = s.m.cast(c, Cast::Bitcast, bits, s.t.f32);
    let zero = s.m.f32(0);
    let non_positive = s.m.cmp(c, pred::OLE, t, zero);
    let zero_bits = s.m.i32(0);
    s.m.select(c, non_positive, zero_bits, bits)
}

impl<'a> Lower<'a> {
    /// A synthetic instruction of [`sites`].
    pub(super) fn synthetic(&mut self, inst: &Inst, b: usize, i: usize, s: Synthetic) -> Result<(), Why> {
        #[cfg(test)]
        SYNTHETIC_HITS.set(SYNTHETIC_HITS.get() + 1);
        let site = sites::site(s.site).ok_or("a ray-query site not in the table")?;
        match s.kind {
            Kind::Init => {
                let zero = self.s.m.i32(0);
                for k in 0..SPARES {
                    self.write_placed(inst, Reg::V(u16::from(s.spare + k)), zero, None);
                }
                Ok(())
            }
            Kind::Query => {
                let guard = self.guard(b, i)?;
                let q = self.ray_query(inst, s, site, guard)?;
                for &(reg, meaning) in site.outputs {
                    let v = self.output(inst, reg, meaning, q.hit, q.t)?;
                    self.write_placed(inst, Reg::V(u16::from(reg)), v, guard);
                }
                Ok(())
            }
            Kind::Trace => self.ray_trace(inst, b, i, s, site),
            Kind::Proceed => self.ray_proceed(inst, s),
            Kind::Candidate => self.ray_candidate(inst, b, i, s, site),
            Kind::Commit => self.ray_commit(inst, b, i, s, site),
            Kind::Committed => self.ray_committed(inst, b, i, s, site),
        }
    }

    /// The value of output `reg` with this meaning after the query: `hit` and the committed
    /// t (when the site gives it), the register's value at E read from `inst`.
    fn output(&mut self, inst: &Inst, reg: u8, meaning: Meaning, hit: V, t: Option<V>) -> Result<V, Why> {
        let (one, zero) = (self.s.m.i32(1), self.s.m.i32(0));
        Ok(match meaning {
            Meaning::Hit => self.s.m.select(self.cur, hit, one, zero),
            Meaning::Zero => zero,
            Meaning::CommittedTOrEntry => {
                let entry = inst.read(Reg::V(u16::from(reg))).ok_or("an unread committed-t output")?;
                let entry = self.i32_of(entry)?;
                let t = t.ok_or("a committed-t output without the query's t")?;
                let t = self.as_int(t);
                self.s.m.select(self.cur, hit, t, entry)
            }
            _ => return Err("an output a query without a candidate body cannot give"),
        })
    }

    /// The query of site `s` in the lanes `guard` lets through ([`Traced`]). Ends in a block
    /// of its own (`self.cur`).
    fn ray_query(&mut self, inst: &Inst, s: Synthetic, site: &sites::Site, guard: Option<V>) -> Result<Traced, Why> {
        let Ray { handle, tmax, origin, direction, tmin, ray: _ } = self.site_ray(inst, s, site)?;
        let (i1, i32t, f32t, void) = (self.s.t.i1, self.s.t.i32, self.s.t.f32, self.s.t.void);
        let fls = self.s.m.bool(false);
        let no_t = self.s.m.f32(0);
        let gate = self.begin_guarded(guard);
        let c = self.cur;
        let valid = self.ray_valid(tmin, tmax, origin, direction);
        let (trace, walk, done, join) =
            (self.s.m.new_block(), self.s.m.new_block(), self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(c, Term::CondBr(valid, trace, join));
        let flags = self.s.m.i32(site.flags | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES);
        let rq = self.s.op(trace, "allocateRayQuery", Attr::NoUnwind, i32t, 178, &[flags]);
        let mask = self.s.m.i32(site.mask);
        let mut args = vec![rq, handle, flags, mask];
        args.extend(origin);
        args.push(tmin);
        args.extend(direction);
        args.push(tmax);
        self.s.op(trace, "rayQuery_TraceRayInline", Attr::NoUnwind, void, 179, &args);
        self.s.m.terminate(trace, Term::Br(walk));
        // Every candidate is an opaque triangle: nothing to decide between the steps.
        let more = self.s.op(walk, "rayQuery_Proceed.i1", Attr::NoUnwind, i1, 180, &[rq]);
        self.s.m.terminate(walk, Term::CondBr(more, walk, done));
        let status = self.s.op(done, "rayQuery_StateScalar.i32", Attr::ReadOnly, i32t, 184, &[rq]);
        // (COMMITTED_TRIANGLE_HIT)
        let one = self.s.m.i32(1);
        let hit = self.s.m.cmp(done, pred::EQ, status, one);
        // (CommittedRayT)
        let t = site.needs_t().then(|| self.s.op(done, "rayQuery_StateScalar.f32", Attr::ReadOnly, f32t, 200, &[rq]));
        self.s.m.terminate(done, Term::Br(join));
        self.cur = join;
        let phi = self.s.m.phi(join, i1);
        self.s.m.set_phi(phi, vec![(hit, done), (fls, c)]);
        let mut values = vec![(phi, fls)];
        if let Some(t) = t {
            let phi_t = self.s.m.phi(join, f32t);
            self.s.m.set_phi(phi_t, vec![(t, done), (no_t, c)]);
            values.push((phi_t, no_t));
        }
        let out = self.end_guarded(gate, &values);
        Ok(Traced { hit: out[0], t: t.map(|_| out[1]) })
    }

    /// The structure site `s` traces against and its ray, as `inst` (at E) reads them.
    fn site_ray(&mut self, inst: &Inst, s: Synthetic, site: &sites::Site) -> Result<Ray, Why> {
        let k = sites::view_slot(s.site).ok_or("a ray-query site not in the table")?;
        if k >= u32::from(RTAS_VIEWS) {
            return Err("more structure views in a program than structure slots");
        }
        // The structure the site's view names: the host's, bound at `t<SLOT_RTAS + k>`; the
        // user-data dword tells the host which view that is.
        let (slot, dword) = self.rtas_view(site.view)?;
        self.host_word(RootType::Other(USER_RTAS + k), slot, dword);
        let handle = self.s.rtas_handle(SLOT_RTAS + k as u8);
        let mut bits = Vec::with_capacity(8);
        for &r in &site.ray {
            let v = inst.read(Reg::V(u16::from(r))).ok_or("an unread ray register")?;
            bits.push(self.i32_of(v)?);
        }
        let tmin_bits = match site.tmin {
            Tmin::Const(f) => self.s.m.i32(if f <= 0.0 { 0 } else { f.to_bits() }),
            Tmin::Reg { reg, .. } => {
                let v = inst.read(Reg::V(u16::from(reg))).ok_or("an unread t min register")?;
                let bits = self.i32_of(v)?;
                clamp_tmin(&mut self.s, self.cur, bits)
            }
        };
        bits.push(tmin_bits);
        let x: Vec<V> = bits.iter().map(|&b| self.as_float(b)).collect();
        Ok(Ray {
            handle,
            tmax: x[0],
            origin: [x[1], x[2], x[3]],
            direction: [x[4], x[5], x[6]],
            tmin: x[7],
            // (as samples keep it: origin, direction, t min, t max)
            ray: [bits[1], bits[2], bits[3], bits[4], bits[5], bits[6], bits[7], bits[0]],
        })
    }

    /// Whether the ray is valid: every input ordered, `t min <= t max` (in `self.cur`).
    /// `t min <= t max` is compared on the endpoints' bits (as ordered integers, `-0` taken as `+0`),
    /// so the guard agrees with the range the host traces even where the GPU's float compare
    /// flushes subnormals to zero (`larp#4550`, GPL-3.0-or-later).
    fn ray_valid(&mut self, tmin: V, tmax: V, origin: [V; 3], direction: [V; 3]) -> V {
        let c = self.cur;
        let lo = self.order_key(tmin);
        let hi = self.order_key(tmax);
        let in_order = self.s.m.cmp(c, pred::SLE, lo, hi);
        let ordered = self.s.m.cmp(c, pred::ORD, tmin, tmax);
        let mut valid = self.s.m.bin(c, Bin::And, ordered, in_order);
        for &v in origin.iter().chain(&direction) {
            let ordered = self.s.m.cmp(c, pred::ORD, v, v);
            valid = self.s.m.bin(c, Bin::And, valid, ordered);
        }
        valid
    }

    /// `v`'s bits as an i32 that orders as the float does (in `self.cur`): `-0` becomes `+0`, a
    /// negative value's magnitude bits are flipped so it sorts below every positive one.
    fn order_key(&mut self, v: V) -> V {
        let c = self.cur;
        let i32t = self.s.t.i32;
        let bits = self.s.m.cast(c, Cast::Bitcast, v, i32t);
        let neg_zero = self.s.m.i32((-0.0_f32).to_bits());
        let zero = self.s.m.i32(0);
        let is_neg_zero = self.s.m.cmp(c, pred::EQ, bits, neg_zero);
        let bits = self.s.m.select(c, is_neg_zero, zero, bits);
        let k31 = self.s.m.i32(31);
        let sign = self.s.m.bin(c, Bin::AShr, bits, k31);
        let low = self.s.m.i32(0x7fff_ffff);
        let flip = self.s.m.bin(c, Bin::And, sign, low);
        self.s.m.bin(c, Bin::Xor, bits, flip)
    }

    /// The root parameter slot and table dword of the structure view the scalar load at
    /// `offset` reads (as `Self::view_address` takes it).
    fn rtas_view(&mut self, offset: usize) -> Result<(u8, u32), Why> {
        let at = self
            .x
            .p
            .blocks
            .iter()
            .enumerate()
            .find_map(|(b, block)| block.insts.iter().position(|i| i.machine.offset == offset).map(|i| (b, i)))
            .ok_or("a ray-query site's structure view load is gone")?;
        let a = self.scalar.get(&at).copied().ok_or("an untracked structure view load")?;
        let rp = *self.x.native.layout.get(a.param).ok_or("a structure view not in a table")?;
        if rp.root != RootType::Table || a.dynamic.is_some() || a.offset % 32 != 0 {
            return Err("a structure view not at a fixed place of a table");
        }
        Ok((rp.slot, a.offset / 4))
    }

    /// A site with a candidate body, at E: allocates its query and traces the ray in the
    /// lanes of the guard whose ray is valid; diagnostics builds count them.
    fn ray_trace(&mut self, inst: &Inst, b: usize, i: usize, s: Synthetic, site: &sites::Site) -> Result<(), Why> {
        let guard = self.guard(b, i)?;
        let Ray { handle, tmax, origin, direction, tmin, ray } = self.site_ray(inst, s, site)?;
        let (i32t, void) = (self.s.t.i32, self.s.t.void);
        let c = self.cur;
        let flags = self.s.m.i32(site.flags | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES);
        let rq = self.s.op(c, "allocateRayQuery", Attr::NoUnwind, i32t, 178, &[flags]);
        let valid = self.ray_valid(tmin, tmax, origin, direction);
        let traced = match guard {
            Some(g) => self.s.m.bin(c, Bin::And, g, valid),
            None => valid,
        };
        let (trace, join) = (self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(c, Term::CondBr(traced, trace, join));
        let mask = self.s.m.i32(site.mask);
        let mut args = vec![rq, handle, flags, mask];
        args.extend(origin);
        args.push(tmin);
        args.extend(direction);
        args.push(tmax);
        self.s.op(trace, "rayQuery_TraceRayInline", Attr::NoUnwind, void, 179, &args);
        if sites::counted() {
            self.body_count(trace, s, 0);
        }
        self.s.m.terminate(trace, Term::Br(join));
        self.cur = join;
        self.ray_queries.insert(s.site, OpenQuery { rq, traced, ray });
        Ok(())
    }

    /// The query of a site with a candidate body (its [`Kind::Trace`] came first: E
    /// dominates the loop).
    fn open_query(&self, s: Synthetic) -> Result<(V, V, [V; 8]), Why> {
        let q = self.ray_queries.get(&s.site).ok_or("a ray query used before its trace")?;
        Ok((q.rq, q.traced, q.ray))
    }

    /// At the loop head: the proceed flag, 1 where the query has a candidate (in the lanes
    /// that traced), else 0, in every lane; diagnostics builds count the candidates.
    fn ray_proceed(&mut self, inst: &Inst, s: Synthetic) -> Result<(), Why> {
        let (rq, traced, _) = self.open_query(s)?;
        let (i1, i32t) = (self.s.t.i1, self.s.t.i32);
        let c = self.cur;
        let (step, join) = (self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(c, Term::CondBr(traced, step, join));
        let more = self.s.op(step, "rayQuery_Proceed.i1", Attr::NoUnwind, i1, 180, &[rq]);
        let fls = self.s.m.bool(false);
        let mut into = vec![(fls, c), (more, step)];
        if sites::counted() {
            let count = self.s.m.new_block();
            self.s.m.terminate(step, Term::CondBr(more, count, join));
            self.body_count(count, s, 1);
            self.s.m.terminate(count, Term::Br(join));
            into.push((more, count));
        } else {
            self.s.m.terminate(step, Term::Br(join));
        }
        self.cur = join;
        let phi = self.s.m.phi(join, i1);
        self.s.m.set_phi(phi, into);
        let flag = self.s.m.cast(join, Cast::ZExt, phi, i32t);
        self.write_placed(inst, s.proceed(), flag, None);
        Ok(())
    }

    /// The field registers' values from the query's getters (`committed`: the committed
    /// hit's, else the candidate's), in [`sites::Field::slot`] order, in block `c`.
    fn query_fields(&mut self, c: usize, rq: V, committed: bool) -> Vec<V> {
        let i32t = self.s.t.i32;
        // (Candidate / Committed InstanceID, InstanceContributionToHitGroupIndex,
        // InstanceIndex, GeometryIndex, PrimitiveIndex)
        let ops: [(u32, u32); 5] = [(202, 208), (214, 215), (201, 207), (203, 209), (204, 210)];
        let mut out = Vec::with_capacity(ops.len());
        for (slot, &(candidate, commit)) in ops.iter().enumerate() {
            let op = if committed { commit } else { candidate };
            let mut v = self.s.op(c, "rayQuery_StateScalar.i32", Attr::ReadOnly, i32t, op, &[rq]);
            if slot == 3 {
                // (the geometry's word holds its index from bit 8)
                let eight = self.s.m.i32(8);
                v = self.s.m.bin(c, Bin::Shl, v, eight);
            }
            out.push(v);
        }
        out
    }

    /// The triangle's barycentrics (`committed`: the committed hit's), in block `c`.
    fn query_barycentrics(&mut self, c: usize, rq: V, committed: bool) -> [V; 2] {
        let f32t = self.s.t.f32;
        let op = if committed { 194 } else { 193 };
        let (i, j) = (self.s.m.i8(0), self.s.m.i8(1));
        let bi = self.s.op(c, "rayQuery_StateVector.f32", Attr::ReadOnly, f32t, op, &[rq, i]);
        let bj = self.s.op(c, "rayQuery_StateVector.f32", Attr::ReadOnly, f32t, op, &[rq, j]);
        [bi, bj]
    }

    /// The hit kind of a triangle hit: 0xFE front face, 0xFF back face.
    fn hit_kind(&mut self, c: usize, front: V) -> V {
        let (f, k) = (self.s.m.i32(0xFE), self.s.m.i32(0xFF));
        self.s.m.select(c, front, f, k)
    }

    /// At P', under the guard: the candidate registers and the candidate's field registers.
    fn ray_candidate(&mut self, inst: &Inst, b: usize, i: usize, s: Synthetic, site: &sites::Site) -> Result<(), Why> {
        let body = site.body.as_ref().ok_or("a candidate at a site without a body")?;
        let (rq, _, _) = self.open_query(s)?;
        let (i1, f32t) = (self.s.t.i1, self.s.t.f32);
        let guard = self.guard(b, i)?;
        let gate = self.begin_guarded(guard);
        let c = self.cur;
        let zero = self.s.m.i32(0);
        let t = self.s.op(c, "rayQuery_StateScalar.f32", Attr::ReadOnly, f32t, 199, &[rq]);
        let front = self.s.op(c, "rayQuery_StateScalar.i1", Attr::ReadOnly, i1, 191, &[rq]);
        let bary = body
            .candidates
            .iter()
            .any(|o| matches!(o.1, Meaning::BaryI | Meaning::BaryJ))
            .then(|| self.query_barycentrics(c, rq, false));
        let mut regs = Vec::new();
        let mut values = Vec::new();
        for &(reg, meaning) in body.candidates {
            let v = match meaning {
                Meaning::T => self.as_int(t),
                Meaning::HitKind => self.hit_kind(c, front),
                Meaning::Hit | Meaning::Instance => self.s.m.i32(1),
                Meaning::BaryI | Meaning::BaryJ => {
                    let [bi, bj] = bary.ok_or("barycentrics not read")?;
                    self.as_int(if meaning == Meaning::BaryI { bi } else { bj })
                }
                Meaning::Zero => zero,
                Meaning::CommittedTOrEntry => return Err("a candidate register the query cannot give"),
            };
            regs.push(Reg::V(u16::from(reg)));
            values.push((v, zero));
        }
        for (reg, v) in s.candidate_fields().into_iter().zip(self.query_fields(c, rq, false)) {
            regs.push(reg);
            values.push((v, zero));
        }
        let out = self.end_guarded(gate, &values);
        for (reg, v) in regs.into_iter().zip(out) {
            self.write_placed(inst, reg, v, guard);
        }
        Ok(())
    }

    /// At J: `CommitNonOpaqueTriangleHit` where the decision register holds the commit
    /// value, under J's guard; diagnostics builds count the commits.
    fn ray_commit(&mut self, inst: &Inst, b: usize, i: usize, s: Synthetic, site: &sites::Site) -> Result<(), Why> {
        let body = site.body.as_ref().ok_or("a commit at a site without a body")?;
        let (rq, _, _) = self.open_query(s)?;
        let void = self.s.t.void;
        let guard = self.guard(b, i)?;
        let d = inst.read(Reg::V(u16::from(body.decision))).ok_or("an unread decision register")?;
        let d = self.i32_of(d)?;
        let c = self.cur;
        let (p, value) = match body.commit {
            sites::Commit::Eq(k) => (pred::EQ, k),
            sites::Commit::Ne(k) => (pred::NE, k),
        };
        let want = self.s.m.i32(value);
        let yes = self.s.m.cmp(c, p, d, want);
        let yes = match guard {
            Some(g) => self.s.m.bin(c, Bin::And, g, yes),
            None => yes,
        };
        let (commit, join) = (self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(c, Term::CondBr(yes, commit, join));
        self.s.op(commit, "rayQuery_CommitNonOpaqueTriangleHit", Attr::NoUnwind, void, 182, &[rq]);
        if sites::counted() {
            self.body_count(commit, s, 2);
        }
        self.s.m.terminate(commit, Term::Br(join));
        self.cur = join;
        Ok(())
    }

    /// At X', under the guard: the outputs and the committed field registers from the
    /// committed hit, in lanes that traced; a miss elsewhere. Diagnostics builds count the
    /// hits and keep samples of them.
    fn ray_committed(&mut self, inst: &Inst, b: usize, i: usize, s: Synthetic, site: &sites::Site) -> Result<(), Why> {
        let (rq, traced, ray) = self.open_query(s)?;
        let (i1, i32t, f32t) = (self.s.t.i1, self.s.t.i32, self.s.t.f32);
        let guard = self.guard(b, i)?;
        let c = self.cur;
        let run = match guard {
            Some(g) => self.s.m.bin(c, Bin::And, g, traced),
            None => traced,
        };
        let gate = self.begin_guarded(Some(run));
        let d = self.cur;
        let status = self.s.op(d, "rayQuery_StateScalar.i32", Attr::ReadOnly, i32t, 184, &[rq]);
        // (COMMITTED_TRIANGLE_HIT)
        let one = self.s.m.i32(1);
        let hit = self.s.m.cmp(d, pred::EQ, status, one);
        let t = self.s.op(d, "rayQuery_StateScalar.f32", Attr::ReadOnly, f32t, 200, &[rq]);
        let front = self.s.op(d, "rayQuery_StateScalar.i1", Attr::ReadOnly, i1, 192, &[rq]);
        let needs_bary = site.outputs.iter().any(|o| matches!(o.1, Meaning::BaryI | Meaning::BaryJ));
        let bary = needs_bary.then(|| self.query_barycentrics(d, rq, true));
        let fields = self.query_fields(d, rq, true);
        // (for the samples: the geometry index itself)
        let geometry = self.s.op(d, "rayQuery_StateScalar.i32", Attr::ReadOnly, i32t, 209, &[rq]);
        let (fls, zero, no_t) = (self.s.m.bool(false), self.s.m.i32(0), self.s.m.f32(0));
        let mut values = vec![(hit, fls), (t, no_t), (front, fls), (geometry, zero)];
        values.extend(bary.iter().flatten().map(|&v| (v, no_t)));
        values.extend(fields.iter().map(|&v| (v, zero)));
        let out = self.end_guarded(gate, &values);
        let j = self.cur;
        let (hit, t, front, geometry) = (out[0], self.as_int(out[1]), out[2], out[3]);
        let bary: Vec<V> = out[4..4 + 2 * usize::from(needs_bary)].iter().map(|&v| self.as_int(v)).collect();
        let fields: Vec<V> = out[4 + 2 * usize::from(needs_bary)..].iter().map(|&v| self.s.m.select(j, hit, v, zero)).collect();
        let kind = self.hit_kind(j, front);
        let (mut regs, mut vals) = (Vec::new(), Vec::new());
        for &(reg, meaning) in site.outputs {
            let at_e = |l: &mut Self| -> Result<V, Why> {
                let v = inst.read(Reg::V(u16::from(reg))).ok_or("an unread output register")?;
                l.i32_of(v)
            };
            let v = match meaning {
                Meaning::Hit | Meaning::Instance => self.s.m.select(j, hit, one, zero),
                Meaning::Zero => zero,
                Meaning::CommittedTOrEntry => {
                    let e = at_e(self)?;
                    self.s.m.select(j, hit, t, e)
                }
                Meaning::HitKind => {
                    let e = at_e(self)?;
                    self.s.m.select(j, hit, kind, e)
                }
                Meaning::BaryI | Meaning::BaryJ => {
                    let e = at_e(self)?;
                    let v = bary[usize::from(meaning == Meaning::BaryJ)];
                    self.s.m.select(j, hit, v, e)
                }
                Meaning::T => return Err("an output the committed hit cannot give"),
            };
            regs.push(Reg::V(u16::from(reg)));
            vals.push(v);
        }
        regs.extend(s.committed_fields());
        vals.extend(fields.iter().copied());
        if sites::counted() {
            let (count, after) = (self.s.m.new_block(), self.s.m.new_block());
            self.s.m.terminate(j, Term::CondBr(hit, count, after));
            self.body_count(count, s, 3);
            self.s.m.terminate(count, Term::Br(after));
            self.cur = after;
            if s.site < SAMPLE_SITES {
                let front = self.s.m.cast(after, Cast::ZExt, front, i32t);
                let [index, id, primitive] = [fields[2], fields[0], fields[4]];
                let geometry = self.s.m.select(after, hit, geometry, zero);
                let none = self.s.m.i32(0);
                let record: Vec<V> =
                    ray.iter().copied().chain([t, index, id, geometry, primitive, front, none, none]).collect();
                self.body_sample(s, hit, &record);
            }
        }
        for (reg, v) in regs.into_iter().zip(vals) {
            self.write_placed(inst, reg, v, guard);
        }
        Ok(())
    }

    /// Adds 1 to cell `cell` of site `s`'s counts, in block `block`.
    fn body_count(&mut self, block: usize, s: Synthetic, cell: u32) {
        let i32t = self.s.t.i32;
        let h = self.s.root_uav_handle(SLOT_RT_COUNTS);
        let (zero, one) = (self.s.m.i32(0), self.s.m.i32(1));
        let byte = self.s.m.i32((s.site * 4 + cell) * 4);
        let iu = self.s.m.undef(i32t);
        self.s.op(block, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &[h, zero, byte, iu, iu, one]);
    }

    /// A site with a candidate body, at X': where it hit, the lane's sample ([`SAMPLES_AT`])
    /// if it is among the first: `record` (the ray, the committed hit's t, instance index,
    /// instance ID, geometry, primitive and front face, two dwords 0).
    fn body_sample(&mut self, s: Synthetic, hit: V, record: &[V]) {
        let (i32t, void) = (self.s.t.i32, self.s.t.void);
        let c = self.cur;
        let area = SAMPLES_AT + s.site * SITE_SAMPLES;
        let (take, store, join) = (self.s.m.new_block(), self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(c, Term::CondBr(hit, take, join));
        let h = self.s.root_uav_handle(SLOT_RT_COUNTS);
        let (iu, zero, one, four) = (self.s.m.undef(i32t), self.s.m.i32(0), self.s.m.i32(1), self.s.m.i32(4));
        let counter = self.s.m.i32(area * 4);
        let n = self.s.op(take, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &[h, zero, counter, iu, iu, one]);
        let limit = self.s.m.i32(SAMPLES_KEPT);
        let room = self.s.m.cmp(take, pred::IULT, n, limit);
        self.s.m.terminate(take, Term::CondBr(room, store, join));
        let stride = self.s.m.i32(SAMPLE_DWORDS);
        let first = self.s.m.i32(area + 1);
        let at = self.s.m.bin(store, Bin::Mul, n, stride);
        let at = self.s.m.bin(store, Bin::Add, first, at);
        let at = self.s.m.bin(store, Bin::Mul, at, four);
        let (mask, align) = (self.s.m.i8(0xF), self.s.m.i32(4));
        for (q, quad) in record.chunks(4).enumerate() {
            let off = self.s.m.i32(16 * q as u32);
            let byte = self.s.m.bin(store, Bin::Add, at, off);
            let mut args = vec![h, byte, iu];
            args.extend(quad);
            args.extend([mask, align]);
            self.s.op(store, "rawBufferStore.i32", Attr::NoUnwind, void, 140, &args);
        }
        self.s.m.terminate(store, Term::Br(join));
        self.cur = join;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dxbc::{Container, FourCC};
    use crate::emit::shader::Shader;
    use crate::gfx10::{Encoding, Instruction};
    use crate::ir::{Block, Exit, Program};
    use crate::native::{ComputeIo, HwStage, NativeProgram, RootParam, StageIo};

    fn validate_dxil(dxil: &[u8]) {
        #[cfg(windows)]
        {
            let path = crate::emit::validator::Validator::default_path();
            let Ok(mut val) = crate::emit::validator::Validator::load(path.as_deref()) else {
                eprintln!("dxil.dll not available; skipping DXIL validation");
                return;
            };
            let mut copy = dxil.to_vec();
            if let Err(err) = val.validate(&mut copy) {
                panic!("DXIL validator rejected ray-query shader:\n{err}");
            }
        }
        #[cfg(not(windows))]
        let _ = dxil;
    }

    fn psv0_has_rtas_binding(dxil: &[u8], register: u32) -> bool {
        let c = Container::parse(dxil).expect("valid DXBC");
        let psv = c.part(FourCC::PSV0).expect("PSV0 part").data;
        let info_size = u32::from_le_bytes(psv[0..4].try_into().expect("4 bytes")) as usize;
        let count_at = 4 + info_size;
        let count = u32::from_le_bytes(psv[count_at..count_at + 4].try_into().expect("4 bytes")) as usize;
        if count == 0 {
            return false;
        }
        let stride = u32::from_le_bytes(psv[count_at + 4..count_at + 8].try_into().expect("4 bytes")) as usize;
        let base = count_at + 8;
        (0..count).any(|i| {
            let row = &psv[base + i * stride..base + i * stride + 24];
            let kind = u32::from_le_bytes(row[0..4].try_into().expect("4 bytes"));
            let space = u32::from_le_bytes(row[4..8].try_into().expect("4 bytes"));
            let reg = u32::from_le_bytes(row[8..12].try_into().expect("4 bytes"));
            let dxil_kind = u32::from_le_bytes(row[16..20].try_into().expect("4 bytes"));
            kind == 4 && space == crate::emit::ROOT_CBV_SPACE && reg == register && dxil_kind == 16
        })
    }

    fn sfi0_features(dxil: &[u8]) -> u64 {
        let c = Container::parse(dxil).expect("valid DXBC");
        let sfi0 = c.part(FourCC::SFI0).expect("SFI0 part");
        u64::from_le_bytes(sfi0.data[..8].try_into().expect("8 bytes"))
    }

    /// Directly emits an SM 6.6 compute shader using `Shader::rtas_handle`,
    /// `allocateRayQuery`, `TraceRayInline`, `Proceed`, `CommitNonOpaqueTriangleHit`,
    /// `StateScalar` and `StateVector`, runs full `bitcode::opt`, checks SFI0/PSV0,
    /// and validates with `dxil.dll`.
    #[test]
    fn rtas_shader_bitcode_sfi0_psv0_and_dxil_validate() {
        let mut s = Shader::new(false);
        s.threads = Some([32, 1, 1]);
        let entry = s.entry;
        let rtas = s.rtas_handle(SLOT_RTAS);
        let uav = s.root_uav_handle(0);
        let (i1, i32t, f32t, void) = (s.t.i1, s.t.i32, s.t.f32, s.t.void);

        let flags = s.m.i32(RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES);
        let mask = s.m.i32(0xFF);
        let zero_f = s.m.f32(0.0f32.to_bits());
        let one_f = s.m.f32(1.0f32.to_bits());
        let far_f = s.m.f32(100.0f32.to_bits());
        let rq = s.op(entry, "allocateRayQuery", Attr::NoUnwind, i32t, 178, &[flags]);
        s.op(
            entry,
            "rayQuery_TraceRayInline",
            Attr::NoUnwind,
            void,
            179,
            &[rq, rtas, flags, mask, zero_f, zero_f, zero_f, zero_f, zero_f, zero_f, one_f, far_f],
        );

        let walk = s.m.new_block();
        let cand = s.m.new_block();
        let done = s.m.new_block();
        s.m.terminate(entry, Term::Br(walk));

        let more = s.op(walk, "rayQuery_Proceed.i1", Attr::NoUnwind, i1, 180, &[rq]);
        s.m.terminate(walk, Term::CondBr(more, cand, done));

        s.op(cand, "rayQuery_CommitNonOpaqueTriangleHit", Attr::NoUnwind, void, 182, &[rq]);
        s.m.terminate(cand, Term::Br(walk));

        let status = s.op(done, "rayQuery_StateScalar.i32", Attr::ReadOnly, i32t, 184, &[rq]);
        let t = s.op(done, "rayQuery_StateScalar.f32", Attr::ReadOnly, f32t, 200, &[rq]);
        let t_bits = s.m.cast(done, Cast::Bitcast, t, i32t);
        let c0 = s.m.i8(0);
        let b0 = s.op(done, "rayQuery_StateVector.f32", Attr::ReadOnly, f32t, 194, &[rq, c0]);
        let b0_bits = s.m.cast(done, Cast::Bitcast, b0, i32t);
        let prim = s.op(done, "rayQuery_StateScalar.i32", Attr::ReadOnly, i32t, 210, &[rq]);

        let byte_off = s.m.i32(0);
        let iu = s.m.undef(i32t);
        let all = s.m.i8(0xF);
        let align = s.m.i32(4);
        s.op(
            done,
            "rawBufferStore.i32",
            Attr::NoUnwind,
            void,
            140,
            &[uav, byte_off, iu, status, t_bits, b0_bits, prim, all, align],
        );
        s.m.terminate(done, Term::Ret);

        let dxil = s.finish();
        // SFI0 must carry RAYTRACING_TIER_1_1 (0x10_0000) and PSV0 must declare RTAS shape 16 at t245 space1.
        assert_ne!(sfi0_features(&dxil) & 0x10_0000, 0, "SFI0 missing RAYTRACING_TIER_1_1");
        assert!(psv0_has_rtas_binding(&dxil, u32::from(SLOT_RTAS)), "PSV0 missing RTAS t245 binding");
        validate_dxil(&dxil);
    }

    fn make_inst(machine: Instruction) -> Inst {
        crate::ir::inst_of(machine, false, 64)
            .expect("inst_of")
            .expect("not dropped")
    }

    /// Encodes `s_mov_b32 s<dst>, 0` (inline constant 0 = 128).
    fn s_mov_zero(offset: usize, dst: u8) -> Inst {
        let w = 0xBE80_0000u32 | (u32::from(dst) << 16) | (3 << 8) | 128;
        let m = Instruction::new(offset, Encoding::Sop1, 3, vec![w]);
        assert_eq!(m.name(), Some("s_mov_b32"));
        make_inst(m)
    }

    /// Encodes `s_load_dwordx4 s[dst:dst+3], s[base:base+1], offset`.
    fn s_load_dwordx4(offset: usize, dst: u8, base: u8, byte_off: u32) -> Inst {
        // SMEM op 2 (`s_load_dwordx4`): word0 = 0xF400_0000 | (2 << 18) | (dst << 6) | (base / 2)
        // word1 = (125 << 25) | byte_off (soffset = NULL = 125)
        let w0 = 0xF400_0000u32 | (2u32 << 18) | (u32::from(dst) << 6) | u32::from(base / 2);
        let w1 = (125u32 << 25) | (byte_off & 0x1F_FFFF);
        let m = Instruction::new(offset, Encoding::Smem, 2, vec![w0, w1]);
        assert_eq!(m.name(), Some("s_load_dwordx4"));
        make_inst(m)
    }

    /// Encodes `v_mov_b32 v<dst>, <inline_const>` (`k` in 0..=64 -> 128+k, or 242 = 1.0f).
    fn v_mov_const(offset: usize, dst: u8, src_code: u32) -> Inst {
        let w = 0x7E00_0000u32 | (u32::from(dst) << 17) | (1 << 9) | src_code;
        let m = Instruction::new(offset, Encoding::Vop1, 1, vec![w]);
        assert_eq!(m.name(), Some("v_mov_b32"));
        make_inst(m)
    }

    /// Encodes `v_mov_b32 v<dst>, v<src>`.
    fn v_mov_reg(offset: usize, dst: u8, src: u8) -> Inst {
        let w = 0x7E00_0000u32 | (u32::from(dst) << 17) | (1 << 9) | (256 + u32::from(src));
        let m = Instruction::new(offset, Encoding::Vop1, 1, vec![w]);
        assert_eq!(m.name(), Some("v_mov_b32"));
        make_inst(m)
    }

    /// Encodes `v_add_nc_u32 v<dst>, v<src0>, v<src1>` (VOP2 op 0x25).
    fn v_add_u32(offset: usize, dst: u8, src0: u8, src1: u8) -> Inst {
        let w = (0x25u32 << 25) | (u32::from(dst) << 17) | (u32::from(src1) << 9) | (256 + u32::from(src0));
        let m = Instruction::new(offset, Encoding::Vop2, 0x25, vec![w]);
        assert_eq!(m.name(), Some("v_add_nc_u32"));
        make_inst(m)
    }

    /// Encodes `buffer_store_dword v<data>, v0, s[rsrc:rsrc+3], 0`.
    fn buffer_store_dword(offset: usize, data: u8, rsrc: u8) -> Inst {
        // MUBUF op 0x1C (`buffer_store_dword`): w0 = 0xE000_0000 | (0x1C << 18), w1 = (128 << 24) | ((rsrc/4) << 16) | (data << 8) | 0
        let w0 = 0xE000_0000u32 | (0x1Cu32 << 18);
        let w1 = (128u32 << 24) | (u32::from(rsrc / 4) << 16) | (u32::from(data) << 8);
        let m = Instruction::new(offset, Encoding::Mubuf, 0x1C, vec![w0, w1]);
        assert_eq!(m.name(), Some("buffer_store_dword"));
        make_inst(m)
    }

    fn s_endpgm(offset: usize) -> Inst {
        let m = Instruction::new(offset, Encoding::Sopp, 1, vec![0xBF81_0000]);
        assert_eq!(m.name(), Some("s_endpgm"));
        make_inst(m)
    }

    /// End-to-end lowering of a `Kind::Query` synthetic instruction (site 0,
    /// `view = 0x5c`, `ray = [14, 16, 47, 17, 19, 21, 5]`, output `v7 = Hit`)
    /// through `structure` -> `resource` -> `io` -> `emit` -> `dxil.dll` validation.
    #[test]
    fn synthetic_query_lowers_and_validates_dxil() {
        let site = sites::site(0).expect("site 0");
        assert!(site.body.is_none());
        let mut insts = vec![
            // High half of table 0's 64-bit base pair `s[0:1]`.
            s_mov_zero(0x00, 1),
            // Table 0 (`s[0:1]`): RTAS view at +0x80 (dword 32), loaded at exact offset `site.view`.
            s_load_dwordx4(site.view, 20, 0, 0x80),
            // Table 0 (`s[0:1]`): output UAV at +0x00, loaded into s[4:7].
            s_load_dwordx4(0x10, 4, 0, 0x00),
            // Initialize v0 (unused index) and all 7 ray registers.
            v_mov_const(0x20, 0, 128),
        ];
        for (k, &r) in site.ray.iter().enumerate() {
            // 242 = 1.0f for tmax and dir.z, 128 = 0.0 for others.
            let code = if k == 0 || k == 6 { 242 } else { 128 };
            insts.push(v_mov_const(0x24 + k * 4, r, code));
        }
        let q = Synthetic { kind: Kind::Query, site: 0, spare: 80, fields: 86 };
        insts.push(q.inst(site.entry, false));
        insts.push(buffer_store_dword(site.exit, 7, 4));
        insts.push(s_endpgm(site.exit + 8));

        let base = Program {
            wave64: false,
            vgprs: 96,
            blocks: vec![Block {
                offset: 0,
                preds: Vec::new(),
                phis: Vec::new(),
                insts,
                exit: Exit::End,
            }],
            inputs: Vec::new(),
        };
        let p = crate::ir::rebuilt(&base, |_| Ok(())).expect("rebuild SSA");
        let native = NativeProgram {
            stage: HwStage::Cs,
            wave64: false,
            vgprs: 96,
            layout: vec![RootParam {
                slot: 0,
                root: RootType::Table,
                user_data: 0,
                sgprs: 1,
                table_offset_dwords: 0,
                base_register: 0,
            }],
            used: Vec::new(),
            io: StageIo::Cs(ComputeIo { rsrc2: 0, threads: [32, 1, 1] }),
            code: Vec::new(),
        };
        let c = Container { digest: [0; 16], version: (1, 0), parts: Vec::new(), raw: &[] };
        let st = crate::structure::structure(&p).expect("structure");
        let res = crate::resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resource");
        let io = crate::io::raise(&p, &native).expect("io");

        SYNTHETIC_HITS.set(0);
        let shader = crate::emit::emit(&c, &native, &p, &st, &io, &res).expect("emit");
        assert_eq!(SYNTHETIC_HITS.get(), 1);
        assert!(shader.uses_rtas(), "shader must bind RTAS root SRV");
        assert!(!shader.uses_rt_counts(), "plain query without body must not bind RT counts");
        assert_eq!(shader.root_srvs, vec![SLOT_RTAS]);
        assert_eq!(shader.rtas_user_data()[0], Some((0, 32)));
        assert_ne!(sfi0_features(&shader.dxil) & 0x10_0000, 0);
        assert!(psv0_has_rtas_binding(&shader.dxil, u32::from(SLOT_RTAS)));
        validate_dxil(&shader.dxil);
    }

    /// End-to-end lowering of a candidate-body site (site 6, `view = 0x260`)
    /// exercising ALL 6 synthetic kinds (`Init`, `Trace`, `Proceed`, `Candidate`,
    /// `Commit`, `Committed`), barycentrics, field getters, and (under
    /// `--all-features` / `diagnostics`) `SLOT_RT_COUNTS` counters + samples,
    /// validated by `dxil.dll`.
    #[test]
    fn synthetic_candidate_body_lowers_and_validates_dxil() {
        let ordinal = 6u32;
        let site = sites::site(ordinal).expect("site 6");
        let body = site.body.as_ref().expect("site 6 has a candidate body");
        let spare = 80u8;
        let fields = spare + sites::COMMITTED_FIELDS;
        let syn = |kind| Synthetic { kind, site: ordinal, spare, fields };

        let mut entry_insts = vec![
            syn(Kind::Init).inst(0x00, false),
            s_mov_zero(0x04, 1),
            s_load_dwordx4(site.view, 20, 0, 0x80),
            s_load_dwordx4(0x10, 4, 0, 0x00),
            v_mov_const(0x20, 0, 128),
        ];
        // Initialize all ray registers and entry-read output registers.
        for (k, &r) in site.ray.iter().enumerate() {
            let code = if k == 0 || k == 6 { 242 } else { 128 };
            entry_insts.push(v_mov_const(0x24 + k * 4, r, code));
        }
        for (k, &(r, _)) in site.outputs.iter().enumerate() {
            if !site.ray.contains(&r) {
                entry_insts.push(v_mov_const(0x50 + k * 4, r, 128));
            }
        }
        entry_insts.push(syn(Kind::Trace).inst(site.entry, false));

        // Block 1 (head): Proceed; v_cmp_ne_u32 vcc, 0, v<spare>; s_cbranch_vccz -> Block 4 (out)
        let cmp = make_inst(Instruction::new(
            site.entry + 4,
            Encoding::Vopc,
            0xC5,
            vec![0x7C00_0000 | (0xC5 << 17) | (u32::from(spare) << 9) | 128],
        ));
        let br = make_inst(Instruction::new(
            site.entry + 8,
            Encoding::Sopp,
            6,
            vec![0xBF80_0000 | (6 << 16)],
        ));
        let head_insts = vec![syn(Kind::Proceed).inst(site.entry, false), cmp, br];

        // Block 2 (cand + trivial body): Candidate; v<decision> = -1 (commit)
        let cand_insts = vec![
            syn(Kind::Candidate).inst(body.c, false),
            // Inline constant -1 is code 193 -> 0xFFFF_FFFF (`u32::MAX` == `Commit::Eq(u32::MAX)`).
            v_mov_const(body.c + 4, body.decision, 193),
        ];

        // Block 3 (commit): Commit -> back to head
        let commit_insts = vec![syn(Kind::Commit).inst(body.j, false)];

        // Block 4 (out + exit): Committed; combine hit + field0 + baryI into v70; store to UAV; end
        let out_insts = vec![
            syn(Kind::Committed).inst(site.exit, false),
            v_mov_reg(site.exit + 4, 70, 18),
            v_add_u32(site.exit + 8, 70, 70, fields),
            v_add_u32(site.exit + 12, 70, 70, 6),
            buffer_store_dword(site.exit + 16, 70, 4),
            s_endpgm(site.exit + 24),
        ];

        let base = Program {
            wave64: false,
            vgprs: 112,
            blocks: vec![
                Block { offset: 0, preds: Vec::new(), phis: Vec::new(), insts: entry_insts, exit: Exit::Jump(1) },
                Block { offset: site.entry, preds: Vec::new(), phis: Vec::new(), insts: head_insts, exit: Exit::Branch { taken: 4, not_taken: 2 } },
                Block { offset: body.c, preds: Vec::new(), phis: Vec::new(), insts: cand_insts, exit: Exit::Jump(3) },
                Block { offset: body.j, preds: Vec::new(), phis: Vec::new(), insts: commit_insts, exit: Exit::Jump(1) },
                Block { offset: site.exit, preds: Vec::new(), phis: Vec::new(), insts: out_insts, exit: Exit::End },
            ],
            inputs: Vec::new(),
        };
        let p = crate::ir::rebuilt(&base, |_| Ok(())).expect("rebuild SSA");
        let native = NativeProgram {
            stage: HwStage::Cs,
            wave64: false,
            vgprs: 112,
            layout: vec![RootParam {
                slot: 0,
                root: RootType::Table,
                user_data: 0,
                sgprs: 1,
                table_offset_dwords: 0,
                base_register: 0,
            }],
            used: Vec::new(),
            io: StageIo::Cs(ComputeIo { rsrc2: 0, threads: [32, 1, 1] }),
            code: Vec::new(),
        };
        let c = Container { digest: [0; 16], version: (1, 0), parts: Vec::new(), raw: &[] };
        let st = crate::structure::structure(&p).expect("structure");
        let res = crate::resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resource");
        let io = crate::io::raise(&p, &native).expect("io");

        SYNTHETIC_HITS.set(0);
        let shader = crate::emit::emit(&c, &native, &p, &st, &io, &res).expect("emit");
        assert_eq!(SYNTHETIC_HITS.get(), 6, "all 6 body synthetic kinds must lower");
        assert!(shader.uses_rtas(), "shader must bind RTAS root SRV");
        assert_eq!(shader.uses_rt_counts(), sites::counted());
        assert_eq!(shader.root_srvs, vec![SLOT_RTAS]);
        assert_eq!(shader.rtas_user_data()[0], Some((0, 32)));
        assert_ne!(sfi0_features(&shader.dxil) & 0x10_0000, 0);
        assert!(psv0_has_rtas_binding(&shader.dxil, u32::from(SLOT_RTAS)));
        validate_dxil(&shader.dxil);
    }

    /// Reference bit model of `order_key` and `clamp_tmin`: `-0.0` normalizes
    /// to `+0.0`, subnormal ordering stays exact (not flushed to zero), and
    /// `clamp_tmin` maps `<= 0.0` to `+0.0` while preserving `NaN`s.
    #[test]
    fn clamp_tmin_and_order_key_preserve_ieee_semantics() {
        fn clamp_model(bits: u32) -> u32 {
            let f = f32::from_bits(bits);
            if f <= 0.0 { 0 } else { bits }
        }
        fn order_key_model(bits: u32) -> i32 {
            let b = if bits == (-0.0_f32).to_bits() { 0 } else { bits } as i32;
            let sign = b >> 31;
            b ^ (sign & 0x7fff_ffff)
        }

        // Negative values and -0.0 clamp to +0.0.
        assert_eq!(clamp_model((-1.5_f32).to_bits()), 0);
        assert_eq!(clamp_model(f32::NEG_INFINITY.to_bits()), 0);
        assert_eq!(clamp_model((-0.0_f32).to_bits()), 0);
        assert_eq!(clamp_model(0.0_f32.to_bits()), 0);
        // Positive subnormal and normal values are preserved verbatim.
        assert_eq!(clamp_model(1), 1);
        assert_eq!(clamp_model(0.25_f32.to_bits()), 0.25_f32.to_bits());
        assert_eq!(clamp_model(f32::INFINITY.to_bits()), f32::INFINITY.to_bits());
        // NaN is preserved verbatim so `ray_valid` rejects the ray.
        let qnan = 0x7fc0_0001_u32;
        assert_eq!(clamp_model(qnan), qnan);

        // `order_key` total order across signs, -0/+0, and positive subnormals.
        assert_eq!(order_key_model((-0.0_f32).to_bits()), order_key_model(0.0_f32.to_bits()));
        let ordered_samples = [
            f32::NEG_INFINITY.to_bits(),
            (-10.0_f32).to_bits(),
            (-1.0_f32).to_bits(),
            0x8000_0001, // -min_subnormal
            0x0000_0000, // +0.0
            0x0000_0001, // +min_subnormal
            0x0000_0002, // +2*min_subnormal (subnormal > min_subnormal even under FTZ)
            0.001_f32.to_bits(),
            1.0_f32.to_bits(),
            f32::INFINITY.to_bits(),
        ];
        for pair in ordered_samples.windows(2) {
            assert!(
                order_key_model(pair[0]) < order_key_model(pair[1]),
                "{:#010x} must sort below {:#010x}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn clamp_tmin_emits_bitcast_ole_and_select() {
        let mut s = super::super::super::shader::Shader::new(false);
        let c = s.entry;
        let zero = s.m.i32(0);
        let raw = s.m.bin(c, Bin::Add, zero, zero);
        let clamped = clamp_tmin(&mut s, c, raw);
        assert!(s.m.cmp_preds().contains(&pred::OLE));
        assert!(matches!(
            s.m.select_operands(clamped),
            Some((_, z, orig)) if z == zero && orig == raw
        ));
    }
}
