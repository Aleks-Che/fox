//! DXIL inline ray queries (DXR 1.1, shader model 6.5): what a lifted traversal loop becomes on a
//! card with ray-tracing hardware (step P2 of the private plan). This unit emits an opaque-only
//! query: allocate, `TraceRayInline`, a `Proceed` loop that commits nothing (every triangle
//! opaque: the hardware commits the closest), then the committed status and hit distance read
//! after it. Called by nothing yet: the recogniser ([`super::lift`]) decides which loops may use it.
//!
//! Opcodes and operation names as DXIL's specification (DXIL.rst, "RayQuery") gives them:
//! AllocateRayQuery 178, RayQuery_TraceRayInline 179, RayQuery_Proceed 180,
//! RayQuery_CommittedStatus 184, RayQuery_CommittedRayT 200; the committed instance and primitive
//! accessors 207-210. The same values are in VIctory-NVIDIA's lifting module (rq_op, after
//! Leslie-d-a/VIctory-NVIDIA-HWRT and dakisback2, GPL-3.0), checked against, not copied.
//!
//! Before anything calls [`emit`] (review): the commit that first does
//! - raises the module to shader model 6.5 or above and sets the ray-tracing tier 1.1 feature
//!   bit in its shader flags (else the validator or the runtime refuses it);
//! - passes a real handle of an SRV declared as a ray-tracing acceleration structure (the test's
//!   placeholder only checks the declarations);
//! - validates one emitted module with the DXIL validator (a wrong function attribute fails
//!   validation, not compilation: the ops that change the query are plain nounwind, the state
//!   reads readonly, as here).

use super::bitcode::{Attr, Term, V};
use super::shader::Shader;

/// DXIL opcodes of the ray-query operations used here.
pub(crate) mod op {
    pub const ALLOCATE: u32 = 178;
    pub const TRACE_INLINE: u32 = 179;
    pub const PROCEED: u32 = 180;
    pub const COMMITTED_STATUS: u32 = 184;
    pub const COMMITTED_RAY_T: u32 = 200;
    pub const COMMITTED_INSTANCE_INDEX: u32 = 207;
    pub const COMMITTED_INSTANCE_ID: u32 = 208;
    pub const COMMITTED_GEOMETRY_INDEX: u32 = 209;
    pub const COMMITTED_PRIMITIVE_INDEX: u32 = 210;
}

/// `COMMITTED_STATUS` values: nothing hit, a triangle, a procedural primitive.
pub(crate) const COMMITTED_NOTHING: u32 = 0;
pub(crate) const COMMITTED_TRIANGLE: u32 = 1;

/// `RAY_FLAG_FORCE_OPAQUE`: every candidate is opaque, so a query needs no candidate handling.
pub(crate) const RAY_FLAG_FORCE_OPAQUE: u32 = 0x1;

/// A ray: origin, minimum distance, direction, maximum distance (all `f32` values), its flags and
/// instance mask (`i32` values).
pub(crate) struct Ray {
    pub origin: [V; 3],
    pub t_min: V,
    pub direction: [V; 3],
    pub t_max: V,
    pub flags: V,
    pub mask: V,
}

/// What an emitted query leaves for the code after it, in `exit` (the block that code goes on in).
pub(crate) struct Query {
    pub exit: usize,
    /// The query's handle (for further committed-hit reads in `exit`).
    pub handle: V,
    /// `i32`: [`COMMITTED_NOTHING`] or [`COMMITTED_TRIANGLE`].
    pub status: V,
    /// `f32`: the committed hit's distance (meaningless when nothing was hit).
    pub t: V,
}

/// Emits an opaque-only inline query of `ray` against the top level `structure` (a handle of a
/// ray-tracing acceleration structure SRV), starting in `block`, which it terminates. Returns
/// the block after it and the committed status and distance read there.
pub(crate) fn emit(s: &mut Shader, block: usize, structure: V, ray: &Ray) -> Query {
    // The module declares the feature (its shader flags and SFI0's tier 1.1 bit); its shader
    // model is 6.6 already, above the 6.5 ray queries need.
    s.flags |= super::shader::flags::RAYTRACING_TIER_1_1;
    let (i1, i32t, f32t, void) = (s.t.i1, s.t.i32, s.t.f32, s.t.void);
    // The constant flags known at allocation: every candidate is opaque.
    let constant_flags = s.m.i32(RAY_FLAG_FORCE_OPAQUE);
    let handle = s.op(block, "allocateRayQuery", Attr::NoUnwind, i32t, op::ALLOCATE, &[constant_flags]);
    let [ox, oy, oz] = ray.origin;
    let [dx, dy, dz] = ray.direction;
    // The ray's own flags (the console's: ACCEPT_FIRST_HIT, CULL_*, passed through) with
    // FORCE_OPAQUE always among them; DXR lets the dynamic flags add to the constant ones.
    let flags = s.m.bin(block, super::bitcode::Bin::Or, ray.flags, constant_flags);
    s.op(
        block,
        "rayQuery_TraceRayInline",
        Attr::NoUnwind,
        void,
        op::TRACE_INLINE,
        &[handle, structure, flags, ray.mask, ox, oy, oz, ray.t_min, dx, dy, dz, ray.t_max],
    );
    // while (q.Proceed()) {}: with every candidate opaque, nothing is to be done for one.
    let (head, exit) = (s.m.new_block(), s.m.new_block());
    s.m.terminate(block, Term::Br(head));
    let more = s.op(head, "rayQuery_Proceed.i1", Attr::NoUnwind, i1, op::PROCEED, &[handle]);
    s.m.terminate(head, Term::CondBr(more, head, exit));
    let status = s.op(exit, "rayQuery_StateScalar.i32", Attr::ReadOnly, i32t, op::COMMITTED_STATUS, &[handle]);
    let t = s.op(exit, "rayQuery_StateScalar.f32", Attr::ReadOnly, f32t, op::COMMITTED_RAY_T, &[handle]);
    Query { exit, handle, status, t }
}

/// The handle of the top level a lifted query traces: the root SRV at
/// [`super::shader::SLOT_RT_STRUCTURE`], listed with the shader's root SRVs.
pub(crate) fn structure(s: &mut Shader) -> V {
    s.rt_structure_handle(super::shader::SLOT_RT_STRUCTURE)
}

/// A committed hit's `i32` index or id in `block` (`which`: one of [`op`]'s COMMITTED_* index
/// opcodes).
pub(crate) fn committed_index(s: &mut Shader, block: usize, query: V, which: u32) -> V {
    let i32t = s.t.i32;
    s.op(block, "rayQuery_StateScalar.i32", Attr::ReadOnly, i32t, which, &[query])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_opaque_query_is_a_trace_and_a_proceed_loop_then_the_committed_hit() {
        let mut s = Shader::new(false);
        let block = s.entry;
        let f = |s: &mut Shader, x: f32| s.m.f32(x.to_bits());
        let ray = Ray {
            origin: [f(&mut s, 0.0), f(&mut s, 1.0), f(&mut s, 2.0)],
            t_min: f(&mut s, 0.001),
            direction: [f(&mut s, 0.0), f(&mut s, -1.0), f(&mut s, 0.0)],
            t_max: f(&mut s, 1000.0),
            flags: s.m.i32(0),
            mask: s.m.i32(0xff),
        };
        // (A placeholder value stands for the structure's handle: the call's form is what is
        // tested here, not a whole shader.)
        let structure = s.m.i32(0);
        let q = emit(&mut s, block, structure, &ray);
        assert_ne!(q.exit, block);
        assert_ne!(s.flags & crate::emit::shader::flags::RAYTRACING_TIER_1_1, 0, "the feature declared");
        let index = committed_index(&mut s, q.exit, q.handle, op::COMMITTED_INSTANCE_INDEX);
        assert_ne!(index, q.status);
        for name in [
            "dx.op.allocateRayQuery",
            "dx.op.rayQuery_TraceRayInline",
            "dx.op.rayQuery_Proceed.i1",
            "dx.op.rayQuery_StateScalar.i32",
            "dx.op.rayQuery_StateScalar.f32",
        ] {
            assert!(s.m.has_function(name), "{name}");
        }
    }

    #[test]
    fn the_opcodes_are_dxils() {
        assert_eq!((op::ALLOCATE, op::TRACE_INLINE, op::PROCEED), (178, 179, 180));
        assert_eq!((op::COMMITTED_STATUS, op::COMMITTED_RAY_T), (184, 200));
        assert_eq!((op::COMMITTED_INSTANCE_INDEX, op::COMMITTED_PRIMITIVE_INDEX), (207, 210));
    }
}
