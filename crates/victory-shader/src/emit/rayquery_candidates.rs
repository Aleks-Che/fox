//! DXIL inline ray queries with candidate handling (step P3 of the private plan): the non-opaque
//! (any-hit) case that [`super::rayquery::emit`] leaves out, a shadow ray through alpha-tested
//! geometry for one. The query is allocated without `RAY_FLAG_FORCE_OPAQUE`, so the hardware
//! stops at each triangle the structure marks non-opaque (the title's own geometry flags) unless
//! the ray's flags say otherwise; each such candidate is handed to a closure of the caller's (the
//! console's test of it: a texture read and an alpha comparison, say), committed when the closure
//! says so, and traversal goes on. A procedural candidate is passed over (the structures hold
//! triangles only). Called by nothing yet: the recogniser ([`super::lift`]) reports such loops as
//! candidates that are not opaque-only (`opaque: false`) until it can hand their candidate code over.
//!
//! Opcodes and operation names as DXIL's specification (DXIL.rst, "Opcode Table CoreOps", its
//! RayQuery rows) gives them: RayQuery_CommitNonOpaqueTriangleHit 182, RayQuery_CandidateType
//! 185, RayQuery_CandidateTriangleBarycentrics 193, RayQuery_CommittedTriangleBarycentrics 194,
//! RayQuery_CandidateTriangleRayT 199, RayQuery_CandidateInstanceIndex 201,
//! RayQuery_CandidatePrimitiveIndex 204; allocation, trace, `Proceed` and the committed status
//! and distance are [`super::rayquery::op`]'s. `CANDIDATE_TYPE`'s values are the DXR
//! specification's (DirectX-Specs, Raytracing.md: `CANDIDATE_NON_OPAQUE_TRIANGLE` first, so 0).
//! The same opcodes are in VIctory-NVIDIA's lifting module (rq_op), checked against, not copied.
//!
//! DXIL.rst gives neither function attributes nor overload names. Attributes as
//! [`super::rayquery`]'s: the ops that change the query (allocate, trace, `Proceed`, the commit)
//! plain nounwind, the state reads readonly. Names as DXC writes them (`rayQuery_StateScalar.*`,
//! `rayQuery_StateVector.f32` with an `i8` component). `rayquery.rs`'s review list (shader model,
//! a real structure handle, one module through the DXIL validator) holds here as well.
#![allow(dead_code)] // (called by nothing yet: the lifting stage of hardware ray tracing)

use super::bitcode::{Attr, Term, Ty, V, pred};
use super::rayquery::{Query, Ray, op as rq};
use super::shader::Shader;

/// DXIL opcodes of the candidate operations used here, with the committed hit's barycentrics.
pub(crate) mod op {
    pub const COMMIT_NON_OPAQUE_TRIANGLE: u32 = 182;
    pub const CANDIDATE_TYPE: u32 = 185;
    pub const CANDIDATE_BARYCENTRICS: u32 = 193;
    pub const COMMITTED_BARYCENTRICS: u32 = 194;
    pub const CANDIDATE_RAY_T: u32 = 199;
    pub const CANDIDATE_INSTANCE_INDEX: u32 = 201;
    pub const CANDIDATE_PRIMITIVE_INDEX: u32 = 204;
}

/// `CANDIDATE_TYPE` of a triangle candidate (1 is a procedural primitive's).
pub(crate) const CANDIDATE_NON_OPAQUE_TRIANGLE: u32 = 0;

/// The constant ray flags of the allocation: none (no `RAY_FLAG_FORCE_OPAQUE`: candidates are
/// what this query is for).
pub(crate) const ALLOCATE_FLAGS: u32 = 0;

/// Emits an inline query of `ray` against the top level `structure` (a handle of a ray-tracing
/// acceleration structure SRV) that hands each triangle candidate to `on_candidate`, starting in
/// `block`, which it terminates. The closure gets a block made for it and the query's handle (for
/// the candidate reads below); it may make blocks of its own, and returns the block it ends in,
/// unterminated, with an `i1` that is true where the candidate is a hit. That block then commits
/// it or not and goes on to the next `Proceed`. Returns the block after the loop and the committed
/// status and distance read there, as [`super::rayquery::emit`] does.
pub(crate) fn emit_candidates(
    s: &mut Shader,
    block: usize,
    structure: V,
    ray: &Ray,
    on_candidate: impl FnOnce(&mut Shader, usize, V) -> (usize, V),
) -> Query {
    emit_loop(s, block, structure, ray, on_candidate).query
}

/// What [`emit_candidates`] made: the query and, for the tests, each block it ended with its
/// terminator and each operation it called with its block (the closure's are not among them).
struct Loop {
    query: Query,
    #[cfg_attr(not(test), allow(dead_code))]
    ends: Vec<(usize, Term)>,
    #[cfg_attr(not(test), allow(dead_code))]
    calls: Vec<(usize, u32)>,
}

/// The shader, with a note of the operations called and the blocks ended in it here.
struct Emitter<'s> {
    s: &'s mut Shader,
    ends: Vec<(usize, Term)>,
    calls: Vec<(usize, u32)>,
}

impl Emitter<'_> {
    fn op(&mut self, block: usize, name: &str, attr: Attr, ret: Ty, opcode: u32, args: &[V]) -> V {
        self.calls.push((block, opcode));
        self.s.op(block, name, attr, ret, opcode, args)
    }

    fn end(&mut self, block: usize, t: Term) {
        self.ends.push((block, t));
        self.s.m.terminate(block, t);
    }
}

fn emit_loop(
    s: &mut Shader,
    block: usize,
    structure: V,
    ray: &Ray,
    on_candidate: impl FnOnce(&mut Shader, usize, V) -> (usize, V),
) -> Loop {
    // The module declares the feature, as for an opaque query.
    s.flags |= super::shader::flags::RAYTRACING_TIER_1_1;
    let (i1, i32t, f32t, void) = (s.t.i1, s.t.i32, s.t.f32, s.t.void);
    let mut e = Emitter {
        s,
        ends: Vec::new(),
        calls: Vec::new(),
    };
    let constant_flags = e.s.m.i32(ALLOCATE_FLAGS);
    let handle = e.op(
        block,
        "allocateRayQuery",
        Attr::NoUnwind,
        i32t,
        rq::ALLOCATE,
        &[constant_flags],
    );
    let [ox, oy, oz] = ray.origin;
    let [dx, dy, dz] = ray.direction;
    // The ray's own flags as they are (the console's: with ACCEPT_FIRST_HIT the first commit
    // ends the search).
    e.op(
        block,
        "rayQuery_TraceRayInline",
        Attr::NoUnwind,
        void,
        rq::TRACE_INLINE,
        &[
            handle, structure, ray.flags, ray.mask, ox, oy, oz, ray.t_min, dx, dy, dz, ray.t_max,
        ],
    );
    // while (q.Proceed()) {
    //     if (q.CandidateType() == CANDIDATE_NON_OPAQUE_TRIANGLE && on_candidate(q)) {
    //         q.CommitNonOpaqueTriangleHit();
    //     }
    // }
    // with one latch, so the loop has one back edge.
    let (head, candidate, triangle) = (e.s.m.new_block(), e.s.m.new_block(), e.s.m.new_block());
    e.end(block, Term::Br(head));
    let more = e.op(
        head,
        "rayQuery_Proceed.i1",
        Attr::NoUnwind,
        i1,
        rq::PROCEED,
        &[handle],
    );
    let kind = e.op(
        candidate,
        "rayQuery_StateScalar.i32",
        Attr::ReadOnly,
        i32t,
        op::CANDIDATE_TYPE,
        &[handle],
    );
    let triangle_kind = e.s.m.i32(CANDIDATE_NON_OPAQUE_TRIANGLE);
    let is_triangle = e.s.m.cmp(candidate, pred::EQ, kind, triangle_kind);
    // The caller's test of the candidate.
    let (after, hit) = on_candidate(e.s, triangle, handle);
    let (commit, latch, exit) = (e.s.m.new_block(), e.s.m.new_block(), e.s.m.new_block());
    e.end(head, Term::CondBr(more, candidate, exit));
    e.end(candidate, Term::CondBr(is_triangle, triangle, latch));
    e.end(after, Term::CondBr(hit, commit, latch));
    e.op(
        commit,
        "rayQuery_CommitNonOpaqueTriangleHit",
        Attr::NoUnwind,
        void,
        op::COMMIT_NON_OPAQUE_TRIANGLE,
        &[handle],
    );
    e.end(commit, Term::Br(latch));
    e.end(latch, Term::Br(head));
    let status = e.op(
        exit,
        "rayQuery_StateScalar.i32",
        Attr::ReadOnly,
        i32t,
        rq::COMMITTED_STATUS,
        &[handle],
    );
    let t = e.op(
        exit,
        "rayQuery_StateScalar.f32",
        Attr::ReadOnly,
        f32t,
        rq::COMMITTED_RAY_T,
        &[handle],
    );
    Loop {
        query: Query {
            exit,
            handle,
            status,
            t,
        },
        ends: e.ends,
        calls: e.calls,
    }
}

/// The current candidate's `f32` distance along the ray (a triangle candidate's: in the
/// closure's blocks).
pub(crate) fn candidate_t(s: &mut Shader, block: usize, query: V) -> V {
    let f32t = s.t.f32;
    s.op(
        block,
        "rayQuery_StateScalar.f32",
        Attr::ReadOnly,
        f32t,
        op::CANDIDATE_RAY_T,
        &[query],
    )
}

/// The current candidate's `i32` instance or primitive index in `block` (`which`:
/// [`op::CANDIDATE_INSTANCE_INDEX`] or [`op::CANDIDATE_PRIMITIVE_INDEX`]).
pub(crate) fn candidate_index(s: &mut Shader, block: usize, query: V, which: u32) -> V {
    let i32t = s.t.i32;
    s.op(
        block,
        "rayQuery_StateScalar.i32",
        Attr::ReadOnly,
        i32t,
        which,
        &[query],
    )
}

/// A triangle hit's two `f32` barycentrics in `block` (the weights of its second and third
/// vertices): the candidate's ([`op::CANDIDATE_BARYCENTRICS`], in the closure's blocks) or the
/// committed hit's ([`op::COMMITTED_BARYCENTRICS`], after the loop).
pub(crate) fn barycentrics(s: &mut Shader, block: usize, query: V, which: u32) -> [V; 2] {
    let f32t = s.t.f32;
    [0, 1].map(|component| {
        let component = s.m.i8(component);
        s.op(
            block,
            "rayQuery_StateVector.f32",
            Attr::ReadOnly,
            f32t,
            which,
            &[query, component],
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ray(s: &mut Shader) -> Ray {
        let f = |s: &mut Shader, x: f32| s.m.f32(x.to_bits());
        Ray {
            origin: [f(s, 0.0), f(s, 1.0), f(s, 2.0)],
            t_min: f(s, 0.001),
            direction: [f(s, 0.0), f(s, -1.0), f(s, 0.0)],
            t_max: f(s, 1000.0),
            flags: s.m.i32(0),
            mask: s.m.i32(0xff),
        }
    }

    #[test]
    fn a_candidate_query_hands_each_triangle_to_the_closure_and_commits_on_its_word() {
        let mut s = Shader::new(false);
        let block = s.entry;
        let ray = ray(&mut s);
        // (A placeholder value stands for the structure's handle, as in `rayquery.rs`.)
        let structure = s.m.i32(0);
        let mut given = None;
        let l = emit_loop(&mut s, block, structure, &ray, |s, triangle, handle| {
            // A stand-in for an alpha test: the candidate's fields read, a block of the
            // closure's own, and a hit where the candidate is nearer than 10.
            let t = candidate_t(s, triangle, handle);
            let instance = candidate_index(s, triangle, handle, op::CANDIDATE_INSTANCE_INDEX);
            let primitive = candidate_index(s, triangle, handle, op::CANDIDATE_PRIMITIVE_INDEX);
            let [u, v] = barycentrics(s, triangle, handle, op::CANDIDATE_BARYCENTRICS);
            assert_eq!(
                (s.m.type_of(t), s.m.type_of(u), s.m.type_of(v)),
                (s.t.f32, s.t.f32, s.t.f32)
            );
            assert_eq!(
                (s.m.type_of(instance), s.m.type_of(primitive)),
                (s.t.i32, s.t.i32)
            );
            let tested = s.m.new_block();
            s.m.terminate(triangle, Term::Br(tested));
            let ten = s.m.f32(10.0f32.to_bits());
            let hit = s.m.cmp(tested, pred::OLT, t, ten);
            given = Some((triangle, handle, tested, hit));
            (tested, hit)
        });
        let (triangle, handle, after, hit) = given.expect("the closure called");
        let q = &l.query;
        assert_eq!(handle, q.handle, "the closure gets the query's handle");
        assert_ne!(
            s.flags & crate::emit::shader::flags::RAYTRACING_TIER_1_1,
            0,
            "the feature declared"
        );
        let end = |b: usize| {
            l.ends
                .iter()
                .find(|e| e.0 == b)
                .map(|e| e.1)
                .expect("ended")
        };
        // block -> head: Proceed, on to the candidate or out to the exit.
        let Term::Br(head) = end(block) else {
            panic!("{:?}", end(block))
        };
        let Term::CondBr(_, candidate, exit) = end(head) else {
            panic!("{:?}", end(head))
        };
        assert_eq!(exit, q.exit);
        // candidate: a triangle to the closure's block, anything else to the latch.
        let Term::CondBr(_, to_closure, latch) = end(candidate) else {
            panic!("{:?}", end(candidate))
        };
        assert_eq!(to_closure, triangle);
        // The closure's last block: its hit to the commit, else to the latch.
        let Term::CondBr(c, commit, no) = end(after) else {
            panic!("{:?}", end(after))
        };
        assert_eq!(
            (c, no),
            (hit, latch),
            "the closure's commit is the branch's condition"
        );
        assert!(matches!(end(commit), Term::Br(b) if b == latch));
        assert!(
            matches!(end(latch), Term::Br(b) if b == head),
            "back to Proceed"
        );
        assert!(
            !l.ends.iter().any(|e| e.0 == triangle || e.0 == exit),
            "the caller's to end"
        );
        assert_eq!(
            l.calls,
            [
                (block, rq::ALLOCATE),
                (block, rq::TRACE_INLINE),
                (head, rq::PROCEED),
                (candidate, op::CANDIDATE_TYPE),
                (commit, op::COMMIT_NON_OPAQUE_TRIANGLE),
                (exit, rq::COMMITTED_STATUS),
                (exit, rq::COMMITTED_RAY_T),
            ]
        );
        let committed = barycentrics(&mut s, q.exit, q.handle, op::COMMITTED_BARYCENTRICS);
        assert_ne!(committed[0], committed[1]);
        for name in [
            "dx.op.allocateRayQuery",
            "dx.op.rayQuery_TraceRayInline",
            "dx.op.rayQuery_Proceed.i1",
            "dx.op.rayQuery_StateScalar.i32",
            "dx.op.rayQuery_StateScalar.f32",
            "dx.op.rayQuery_StateVector.f32",
            "dx.op.rayQuery_CommitNonOpaqueTriangleHit",
        ] {
            assert!(s.m.has_function(name), "{name}");
        }
    }

    #[test]
    fn a_closure_that_adds_no_block_commits_from_the_one_it_was_given() {
        let mut s = Shader::new(false);
        let block = s.entry;
        let ray = ray(&mut s);
        let structure = s.m.i32(0);
        let mut given = None;
        // Every candidate a hit (an alpha test that always passes).
        let l = emit_loop(&mut s, block, structure, &ray, |s, triangle, _| {
            let yes = s.m.bool(true);
            given = Some((triangle, yes));
            (triangle, yes)
        });
        let (triangle, yes) = given.expect("the closure called");
        let end = |b: usize| {
            l.ends
                .iter()
                .find(|e| e.0 == b)
                .map(|e| e.1)
                .expect("ended")
        };
        let Term::CondBr(c, commit, _) = end(triangle) else {
            panic!("{:?}", end(triangle))
        };
        assert_eq!(c, yes);
        assert!(l.calls.contains(&(commit, op::COMMIT_NON_OPAQUE_TRIANGLE)));
        assert!(s.m.has_function("dx.op.rayQuery_CommitNonOpaqueTriangleHit"));
    }

    #[test]
    fn the_opcodes_are_dxils() {
        assert_eq!(
            (op::COMMIT_NON_OPAQUE_TRIANGLE, op::CANDIDATE_TYPE),
            (182, 185)
        );
        assert_eq!(
            (op::CANDIDATE_BARYCENTRICS, op::COMMITTED_BARYCENTRICS),
            (193, 194)
        );
        assert_eq!(op::CANDIDATE_RAY_T, 199);
        assert_eq!(
            (op::CANDIDATE_INSTANCE_INDEX, op::CANDIDATE_PRIMITIVE_INDEX),
            (201, 204)
        );
        assert_eq!(CANDIDATE_NON_OPAQUE_TRIANGLE, 0);
        assert_eq!(
            ALLOCATE_FLAGS & super::super::rayquery::RAY_FLAG_FORCE_OPAQUE,
            0
        );
    }
}
