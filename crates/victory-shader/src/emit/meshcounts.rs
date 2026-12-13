//! A mesh program's own counts in place of the declared maxima
//! (`VICTORY_MESH_EXACT`, `super::super::meshexact`): the lowering's side.
//!
//! Ported from VODKA / GIMZZY (`crates/larp-shader/src/emit/meshcounts.rs`,
//! GPL-3.0-or-later), stripped to `Off | Live` (zero GPU report buffer).
//!
//! - [`Lower::mesh_counts_at`] runs at the exit of the plan's block D, which
//!   every lane runs once before any export: in `Live` mode it clamps `(v, p)`
//!   to `(max_vertices, max_primitives)`, calls `setMeshOutputCounts(v, p)`,
//!   and pre-culls only primitives `< p`.
//! - The exports guard vertex, primitive, and index writes against `(v, p)`
//!   ([`Lower::mesh_exact_guard`], [`Lower::mesh_check_primitive`]).

use super::super::bitcode::{Attr, Bin, V, pred};
use super::super::meshexact::MeshExact;
use super::{Lower, Why};

impl Lower<'_> {
    /// Whether the count call and the culls wait for the plan's block
    /// (`VICTORY_MESH_EXACT=1` and a plan that holds). Drops a plan whose
    /// block not every lane runs.
    pub(super) fn mesh_exact_live(&mut self) -> bool {
        if let Some(plan) = self.mesh_plan
            && !self.all_lanes(plan.block)
        {
            self.mesh_plan = None;
            self.mesh_class = Some("not every lane");
        }
        self.mesh_mode == MeshExact::Live && self.mesh_plan.is_some()
    }

    /// At the exit of the plan's block (the current block): the program's
    /// own counts, clamped to the declared maxima, and `setMeshOutputCounts` +
    /// pre-cull for live mode.
    pub(super) fn mesh_counts_at(&mut self) -> Result<(), Why> {
        let Some(plan) = self.mesh_plan else {
            return Ok(());
        };
        if self.mesh_mode != MeshExact::Live {
            return Ok(());
        }
        let mesh = self.s.mesh.ok_or("mesh counts outside a mesh program")?;
        let counts = match (self.i32_of(plan.vertices), self.i32_of(plan.primitives)) {
            (Ok(v), Ok(p)) => Some((v, p)),
            _ => None,
        };
        let Some((vr, pr)) = counts else {
            // No value to take: fall back to the declared maxima at this point
            // (since the entry block deferred its call).
            self.mesh_plan = None;
            self.mesh_class = Some("count value missing");
            let void = self.s.t.void;
            let (v, p) = (
                self.s.m.i32(mesh.max_vertices),
                self.s.m.i32(mesh.max_primitives),
            );
            let c = self.cur;
            self.s
                .op(c, "setMeshOutputCounts", Attr::NoUnwind, void, 168, &[v, p]);
            self.mesh_pre_cull(mesh, p, false);
            return Ok(());
        };
        let c = self.cur;
        let (mv, mp) = (
            self.s.m.i32(mesh.max_vertices),
            self.s.m.i32(mesh.max_primitives),
        );
        let v_in = self.s.m.cmp(c, pred::IULT, vr, mv);
        let v = self.s.m.select(c, v_in, vr, mv);
        let p_in = self.s.m.cmp(c, pred::IULT, pr, mp);
        let p = self.s.m.select(c, p_in, pr, mp);
        self.mesh_counts = Some((v, p));
        let void = self.s.t.void;
        self.s
            .op(c, "setMeshOutputCounts", Attr::NoUnwind, void, 168, &[v, p]);
        // Pre-cull primitives below the program's own count before any lane exports.
        self.mesh_pre_cull(mesh, p, true);
        Ok(())
    }

    /// `VICTORY_MESH_EXACT=1`: intersects `guard` with `flat < count` so a lane
    /// at or past the program's own vertex or primitive count writes nothing
    /// (a write past the count passed to `setMeshOutputCounts` is undefined).
    pub(super) fn mesh_exact_guard(
        &mut self,
        guard: Option<V>,
        flat: V,
        primitive: bool,
    ) -> Option<V> {
        let Some((v, p)) = self.mesh_counts else {
            return guard;
        };
        if self.mesh_mode != MeshExact::Live {
            return guard;
        }
        let inside = self
            .s
            .m
            .cmp(self.cur, pred::IULT, flat, if primitive { p } else { v });
        Some(match guard {
            Some(g) => self.s.m.bin(self.cur, Bin::And, g, inside),
            None => inside,
        })
    }

    /// At a lane's primitive export (inside its guard), `culled` is today's
    /// cull and `indices` are the three corners: with `Live`, also culls any
    /// primitive naming a vertex at or past the program's own vertex count.
    pub(super) fn mesh_check_primitive(&mut self, culled: V, indices: [V; 3]) -> V {
        let Some((v, _)) = self.mesh_counts else {
            return culled;
        };
        if self.mesh_mode != MeshExact::Live {
            return culled;
        }
        let c = self.cur;
        let mut past = self.s.m.cmp(c, pred::IUGE, indices[0], v);
        for &i in &indices[1..] {
            let k = self.s.m.cmp(c, pred::IUGE, i, v);
            past = self.s.m.bin(c, Bin::Or, past, k);
        }
        self.s.m.bin(c, Bin::Or, culled, past)
    }
}
