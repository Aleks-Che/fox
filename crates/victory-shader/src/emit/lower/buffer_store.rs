//! Partial-channel typed buffer store lowering (`buffer_store_format_{x,xy,xyz}`,
//! `buffer_store_format_d16_{x,xy,xyz}`, `buffer_store_format_d16_hi_x`).

use super::super::bitcode::{Attr, Bin, V};
use super::super::shader::flags;
use super::{Lower, Why};
use crate::resource::{Site, Source};

impl<'a> Lower<'a> {
    /// Lowers partial-channel (`count < 4`) typed buffer stores via a guarded
    /// load-modify-store (`bufferLoad` + `bufferStore` with mask `0xF`), using
    /// an integer-typed handle `(10 | u, 0x405)` when `VIEW_INTEGER` is set so
    /// untouched channels on wider integer and float views are preserved bit-exact.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn partial_typed_buffer_store(
        &mut self,
        site: Site,
        src: &'a Source,
        u: u32,
        h: V,
        element: V,
        vals: &[V],
        count: u32,
        guard: Option<V>,
    ) -> Result<(), Why> {
        let iu = self.s.m.undef(self.s.t.i32);
        self.s.flags |= flags::TYPED_UAV_LOADS;
        let void = self.s.t.void;
        let mask_all = self.s.m.i8(0xF);
        if let Some((int, _)) = self.integer_view(src)? {
            let h_int = self.handle(site, src, false, (10 | u, 0x405))?;
            let c = self.cur;
            let one = self.s.m.bool(true);
            let not_int = self.s.m.bin(c, Bin::Xor, int, one);
            let int_guard = match guard {
                Some(g) => Some(self.s.m.bin(c, Bin::And, g, int)),
                None => Some(int),
            };
            let flt_guard = match guard {
                Some(g) => Some(self.s.m.bin(c, Bin::And, g, not_int)),
                None => Some(not_int),
            };
            let i32t = self.s.t.i32;
            let res_i32 = self.s.m.named_struct("dx.types.ResRet.i32", vec![i32t; 5]);
            let at = self.begin_guarded(int_guard);
            let prev_i = self.s.op(
                self.cur,
                "bufferLoad.i32",
                Attr::ReadOnly,
                res_i32,
                68,
                &[h_int, element, iu],
            );
            let mut iargs = vec![h_int, element, iu];
            iargs.extend(vals);
            for ch in count..4 {
                iargs.push(self.s.m.extract(self.cur, prev_i, ch));
            }
            iargs.push(mask_all);
            self.s.op(
                self.cur,
                "bufferStore.i32",
                Attr::NoUnwind,
                void,
                69,
                &iargs,
            );
            self.end_guarded(at, &[]);
            let at = self.begin_guarded(flt_guard);
            let prev_f = self.s.op(
                self.cur,
                "bufferLoad.f32",
                Attr::ReadOnly,
                self.s.t.res_ret,
                68,
                &[h, element, iu],
            );
            let mut fargs = vec![h, element, iu];
            for &x in vals {
                fargs.push(self.as_float(x));
            }
            for ch in count..4 {
                fargs.push(self.s.m.extract(self.cur, prev_f, ch));
            }
            fargs.push(mask_all);
            self.s.op(
                self.cur,
                "bufferStore.f32",
                Attr::NoUnwind,
                void,
                69,
                &fargs,
            );
            self.end_guarded(at, &[]);
            return Ok(());
        }
        let at = self.begin_guarded(guard);
        let prev = self.s.op(
            self.cur,
            "bufferLoad.f32",
            Attr::ReadOnly,
            self.s.t.res_ret,
            68,
            &[h, element, iu],
        );
        let mut fargs = vec![h, element, iu];
        for &x in vals {
            fargs.push(self.as_float(x));
        }
        for ch in count..4 {
            fargs.push(self.s.m.extract(self.cur, prev, ch));
        }
        fargs.push(mask_all);
        self.s.op(
            self.cur,
            "bufferStore.f32",
            Attr::NoUnwind,
            void,
            69,
            &fargs,
        );
        self.end_guarded(at, &[]);
        Ok(())
    }
}
