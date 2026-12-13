//! The DSP's convolution, computed on the CPU.
//!
//! The title hands over each impulse response already in the coprocessor's
//! layout. Read from the responses the retail title passes to `XDspActivate`
//! (every block below checked against its neighbours): blocks of 2048 floats, each
//! the unscaled 2048-point FFT of a 2048-sample window of the response that
//! starts one block (1024 samples) before that block's own 1024 samples
//! (window k covers samples (k-1)*1024 .. (k+1)*1024, zeros before 0). The
//! bins are interleaved re/im, 0 to 1023 in natural order; bin 0's imaginary
//! slot is 0 (the Nyquist bin is not kept). A last block that starts with
//! the word 0xFFFFACE1 holds the hardware's schedule and is not response data.
//!
//! With windows like that, an input block zero-padded to 2048 samples and
//! multiplied with window k gives, in the second half of the inverse FFT,
//! that block's part of the output k blocks later: each output block is the
//! second half of IFFT(sum over k of X[t-k] * H[k]) / 2048. How the hardware
//! scales its result is not known; `dsp::GAIN` makes up for it.
//!
//! Flat per-stage twiddle plan, unrolled stages 0/1, split-slice butterfly,
//! modulo-free partitioned MAC, and fused gain ramp adapted from VODKA v0.6.3
//! (GPL-3.0-or-later), preserving VIctory's silence short-circuit, trailing
//! zero IR trimming, and NaN/Inf sanitization.

use std::sync::OnceLock;

pub(super) const B: usize = 1024;
const N: usize = 2 * B;
const FFT_LOG2: u32 = N.trailing_zeros();
const TRAILER: u32 = 0xFFFF_ACE1;

/// Precomputed radix-2 DIT FFT plan with flat per-stage twiddle tables.
struct FftPlan {
    bit_rev: [u16; N],
    fwd_re: Vec<f32>,
    fwd_im: Vec<f32>,
    inv_re: Vec<f32>,
    inv_im: Vec<f32>,
}

fn fft_plan() -> &'static FftPlan {
    static PLAN: OnceLock<FftPlan> = OnceLock::new();
    PLAN.get_or_init(|| {
        let mut bit_rev = [0u16; N];
        let shift = u16::BITS - FFT_LOG2;
        for (i, slot) in bit_rev.iter_mut().enumerate() {
            *slot = (i as u16).reverse_bits() >> shift;
        }
        let mut fwd_re = Vec::with_capacity(N - 1);
        let mut fwd_im = Vec::with_capacity(N - 1);
        let mut inv_re = Vec::with_capacity(N - 1);
        let mut inv_im = Vec::with_capacity(N - 1);
        for stage in 0..FFT_LOG2 {
            let half = 1usize << stage;
            let len = (half << 1) as f64;
            for k in 0..half {
                let angle = 2.0 * std::f64::consts::PI * (k as f64) / len;
                let (sin, cos) = angle.sin_cos();
                let (c, s) = (cos as f32, sin as f32);
                fwd_re.push(c);
                fwd_im.push(-s);
                inv_re.push(c);
                inv_im.push(s);
            }
        }
        FftPlan {
            bit_rev,
            fwd_re,
            fwd_im,
            inv_re,
            inv_im,
        }
    })
}

#[inline(always)]
fn fft_butterfly_block(
    are: &mut [f32],
    aim: &mut [f32],
    bre: &mut [f32],
    bim: &mut [f32],
    wr: &[f32],
    wi: &[f32],
) {
    let len = are
        .len()
        .min(aim.len())
        .min(bre.len())
        .min(bim.len())
        .min(wr.len())
        .min(wi.len());
    let are = &mut are[..len];
    let aim = &mut aim[..len];
    let bre = &mut bre[..len];
    let bim = &mut bim[..len];
    let wr = &wr[..len];
    let wi = &wi[..len];
    for k in 0..len {
        let (ar, ai) = (are[k], aim[k]);
        let (br, bi) = (bre[k], bim[k]);
        let (cr, ci) = (wr[k], wi[k]);
        let tr = br * cr - bi * ci;
        let ti = br * ci + bi * cr;
        are[k] = ar + tr;
        aim[k] = ai + ti;
        bre[k] = ar - tr;
        bim[k] = ai - ti;
    }
}

/// In-place radix-2 DIT FFT over split real/imaginary arrays (unnormalized for
/// both forward and inverse) with unrolled stages 0/1 and split-slice stages
/// 2..log2(N) for LLVM AVX2 auto-vectorization.
fn fft(re: &mut [f32; N], im: &mut [f32; N], inverse: bool) {
    let plan = fft_plan();
    for i in 0..N {
        let j = plan.bit_rev[i] as usize;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let (tw_re, tw_im) = if inverse {
        (plan.inv_re.as_slice(), plan.inv_im.as_slice())
    } else {
        (plan.fwd_re.as_slice(), plan.fwd_im.as_slice())
    };
    // Stage 0 (half = 1): twiddle is (1.0, 0.0).
    for (rc, ic) in re.chunks_exact_mut(2).zip(im.chunks_exact_mut(2)) {
        let (ar, br) = (rc[0], rc[1]);
        let (ai, bi) = (ic[0], ic[1]);
        rc[0] = ar + br;
        rc[1] = ar - br;
        ic[0] = ai + bi;
        ic[1] = ai - bi;
    }
    // Stage 1 (half = 2): two butterflies per 4-element block.
    let (c0r, c0i, c1r, c1i) = (tw_re[1], tw_im[1], tw_re[2], tw_im[2]);
    for (rc, ic) in re.chunks_exact_mut(4).zip(im.chunks_exact_mut(4)) {
        let (t0r, t0i) = (rc[2] * c0r - ic[2] * c0i, rc[2] * c0i + ic[2] * c0r);
        let (t1r, t1i) = (rc[3] * c1r - ic[3] * c1i, rc[3] * c1i + ic[3] * c1r);
        let (a0r, a0i, a1r, a1i) = (rc[0], ic[0], rc[1], ic[1]);
        rc[0] = a0r + t0r;
        ic[0] = a0i + t0i;
        rc[2] = a0r - t0r;
        ic[2] = a0i - t0i;
        rc[1] = a1r + t1r;
        ic[1] = a1i + t1i;
        rc[3] = a1r - t1r;
        ic[3] = a1i - t1i;
    }
    for stage in 2..FFT_LOG2 {
        let half = 1usize << stage;
        let step = half << 1;
        let wr = &tw_re[(half - 1)..(half - 1 + half)];
        let wi = &tw_im[(half - 1)..(half - 1 + half)];
        for (rc, ic) in re.chunks_exact_mut(step).zip(im.chunks_exact_mut(step)) {
            let (are, bre) = rc.split_at_mut(half);
            let (aim, bim) = ic.split_at_mut(half);
            fft_butterfly_block(are, aim, bre, bim, wr, wi);
        }
    }
}

/// One mono convolution stream's state.
pub(super) struct Convolver {
    /// The response's windows: `parts` blocks of 1024 bins, split re/im.
    h_re: Vec<f32>,
    h_im: Vec<f32>,
    parts: usize,
    /// The last `parts` input spectra, a ring; `head` is the next slot to write.
    x_re: Vec<f32>,
    x_im: Vec<f32>,
    head: usize,
    /// Input blocks in a row that were silent: once the ring holds only
    /// silence, the output is silence without any arithmetic.
    quiet: usize,
    /// Pre-allocated FFT scratch buffers (avoids 16 KiB stack traffic per block).
    fft_re: Box<[f32; N]>,
    fft_im: Box<[f32; N]>,
}

impl Convolver {
    /// `None` when the response is not in the layout described above.
    pub(super) fn new(ir: &[f32]) -> Option<Self> {
        if ir.is_empty() || !ir.len().is_multiple_of(N) {
            return None;
        }
        let mut blocks = ir.len() / N;
        if ir[(blocks - 1) * N].to_bits() == TRAILER {
            blocks -= 1;
        }
        // Trailing windows of zeros add nothing.
        while blocks > 0 && ir[(blocks - 1) * N..blocks * N].iter().all(|&v| v == 0.0) {
            blocks -= 1;
        }
        let parts = blocks.max(1);
        let mut h_re = vec![0f32; parts * B];
        let mut h_im = vec![0f32; parts * B];
        for k in 0..blocks {
            let block = &ir[k * N..(k + 1) * N];
            for bin in 0..B {
                let (r, i) = (block[2 * bin], block[2 * bin + 1]);
                // A non-finite value is not response data; leave it out.
                h_re[k * B + bin] = if r.is_finite() { r } else { 0.0 };
                h_im[k * B + bin] = if i.is_finite() { i } else { 0.0 };
            }
        }
        Some(Self {
            h_re,
            h_im,
            parts,
            x_re: vec![0f32; parts * B],
            x_im: vec![0f32; parts * B],
            head: 0,
            quiet: usize::MAX,
            fft_re: Box::new([0.0; N]),
            fft_im: Box::new([0.0; N]),
        })
    }

    /// One block: 1024 input samples in, 1024 output samples out, scaled by
    /// `gain` with linear per-frame ramp `gains = [begin, end]`.
    pub(super) fn process(
        &mut self,
        input: &[f32],
        output: &mut [f32],
        gain: f32,
        gains: [f32; 2],
    ) {
        let silent = input[..B].iter().all(|&v| v == 0.0 || !v.is_finite());
        self.quiet = if silent {
            self.quiet.saturating_add(1)
        } else {
            0
        };
        let head = self.head;
        let head_offset = head * B;
        if silent {
            self.x_re[head_offset..head_offset + B].fill(0.0);
            self.x_im[head_offset..head_offset + B].fill(0.0);
            if self.quiet >= self.parts {
                self.head = if head + 1 == self.parts { 0 } else { head + 1 };
                output[..B].fill(0.0);
                return;
            }
        } else {
            for (r, &v) in self.fft_re[..B].iter_mut().zip(&input[..B]) {
                *r = if v.is_finite() { v } else { 0.0 };
            }
            self.fft_re[B..].fill(0.0);
            self.fft_im.fill(0.0);
            fft(&mut self.fft_re, &mut self.fft_im, false);
            self.x_re[head_offset..head_offset + B].copy_from_slice(&self.fft_re[..B]);
            self.x_im[head_offset..head_offset + B].copy_from_slice(&self.fft_im[..B]);
        }

        // Modulo-free partitioned MAC: sum over k of X[t-k] * H[k].
        let split = head_offset + B;
        let (ring_re_first, ring_re_second) = self.x_re.split_at(split);
        let (ring_im_first, ring_im_second) = self.x_im.split_at(split);
        let (ir_re_first, ir_re_second) = self.h_re.split_at(split);
        let (ir_im_first, ir_im_second) = self.h_im.split_at(split);

        let acc_re = &mut self.fft_re[..B];
        let acc_im = &mut self.fft_im[..B];
        acc_re.fill(0.0);
        acc_im.fill(0.0);
        for (rr, ri, ir, ii) in [
            (ring_re_first, ring_im_first, ir_re_first, ir_im_first),
            (ring_re_second, ring_im_second, ir_re_second, ir_im_second),
        ] {
            for (((xr, xi), ir_p), ii_p) in rr
                .chunks_exact(B)
                .rev()
                .zip(ri.chunks_exact(B).rev())
                .zip(ir.chunks_exact(B))
                .zip(ii.chunks_exact(B))
            {
                for b in 0..B {
                    let (xr_v, xi_v, ir_v, ii_v) = (xr[b], xi[b], ir_p[b], ii_p[b]);
                    acc_re[b] += xr_v * ir_v - xi_v * ii_v;
                    acc_im[b] += xr_v * ii_v + xi_v * ir_v;
                }
            }
        }

        self.head = if head + 1 == self.parts { 0 } else { head + 1 };

        // Real-signal spectrum: upper half mirrors lower half (Nyquist bin stays 0).
        self.fft_re[B] = 0.0;
        self.fft_im[B] = 0.0;
        self.fft_im[0] = 0.0;
        for b in 1..B {
            self.fft_re[N - b] = self.fft_re[b];
            self.fft_im[N - b] = -self.fft_im[b];
        }
        fft(&mut self.fft_re, &mut self.fft_im, true);

        // Fused IFFT normalization, DSP gain, and per-frame linear gain ramp.
        let base_scale = gain / N as f32;
        if gains == [1.0, 1.0] {
            for (dst, &v) in output[..B].iter_mut().zip(&self.fft_re[B..N]) {
                *dst = v * base_scale;
            }
        } else {
            let start = gains[0] * base_scale;
            let step = (gains[1] - gains[0]) * base_scale / B as f32;
            for (i, (dst, &v)) in output[..B]
                .iter_mut()
                .zip(&self.fft_re[B..N])
                .enumerate()
            {
                *dst = v * (start + step * i as f32);
            }
        }
    }
}

/// Builds a response in the hardware layout from time-domain samples, as
/// the title's responses were found to be laid out.
#[cfg(test)]
pub(super) fn layout(ir: &[f32]) -> Vec<f32> {
    // One window more than the response has blocks: its first half holds the last block.
    let blocks = ir.len().div_ceil(B) + 1;
    let mut out = vec![0f32; (blocks + 1) * N];
    for k in 0..blocks {
        let mut re = [0f32; N];
        let mut im = [0f32; N];
        for (i, r) in re.iter_mut().enumerate() {
            let t = (k * B + i) as isize - B as isize;
            if t >= 0 && (t as usize) < ir.len() {
                *r = ir[t as usize];
            }
        }
        fft(&mut re, &mut im, false);
        for bin in 0..B {
            out[k * N + 2 * bin] = re[bin];
            out[k * N + 2 * bin + 1] = if bin == 0 { 0.0 } else { im[bin] };
        }
    }
    out[blocks * N] = f32::from_bits(TRAILER);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_a_direct_convolution_across_blocks() {
        let ir: Vec<f32> = (0..2500)
            .map(|i| ((i * 37 % 101) as f32 - 50.0) / 400.0 * (-(i as f32) / 900.0).exp())
            .collect();
        let mut c = Convolver::new(&layout(&ir)).unwrap();
        let input: Vec<f32> = (0..B * 5)
            .map(|i| ((i * 13 % 29) as f32 - 14.0) / 20.0)
            .collect();
        let mut got = vec![0f32; B * 5];
        for (i, o) in input.chunks(B).zip(got.chunks_mut(B)) {
            c.process(i, o, 1.0, [1.0, 1.0]);
        }
        for n in 0..B * 5 {
            let want: f32 = (0..=n)
                .filter(|&m| n - m < ir.len())
                .map(|m| input[m] * ir[n - m])
                .sum();
            assert!(
                (got[n] - want).abs() < 2e-3,
                "sample {n}: {} vs {want}",
                got[n]
            );
        }
    }

    #[test]
    fn a_silent_ring_gives_silence() {
        let mut c = Convolver::new(&layout(&[1.0, 0.5])).unwrap();
        let mut out = vec![1f32; B];
        for _ in 0..4 {
            c.process(&[0.0; B], &mut out, 1.0, [1.0, 1.0]);
        }
        assert!(out.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn convolution_keeps_partition_order_as_ring_wraps() {
        let weights = [0.5, 0.25, -0.125];
        let mut ir = vec![0.0; N * (weights.len() + 1)];
        for (i, &weight) in weights.iter().enumerate() {
            ir[i * N] = weight;
        }
        ir[weights.len() * N] = f32::from_bits(TRAILER);
        let mut convolver = Convolver::new(&ir).unwrap();
        let inputs = [1.0, 3.0, -2.0, 0.0, 5.0, -4.0, 0.5, 1.0];
        let mut output = [0.0; B];
        for (i, &value) in inputs.iter().enumerate() {
            convolver.process(&[value; B], &mut output, 2.0, [0.5, 1.0]);
            let expected: f32 = weights
                .iter()
                .zip(inputs[..=i].iter().rev())
                .map(|(w, x)| w * x)
                .sum();
            for (j, &sample) in output.iter().enumerate() {
                let ramp = 0.5 + 0.5 * j as f32 / B as f32;
                assert!(
                    (sample - expected * ramp).abs() < 1e-5,
                    "block {i}, sample {j}: {sample} vs {}",
                    expected * ramp
                );
            }
        }
    }

    #[test]
    fn non_finite_inputs_and_trailing_zero_ir_blocks_are_sanitized() {
        let mut ir = layout(&[0.5]);
        // Append two all-zero blocks before the trailer.
        let trailer = ir.split_off(ir.len() - N);
        ir.extend(std::iter::repeat_n(0.0f32, 2 * N));
        ir.extend(trailer);
        let mut c = Convolver::new(&ir).unwrap();
        let mut input = vec![0.0f32; B];
        input[0] = f32::NAN;
        input[1] = f32::INFINITY;
        input[2] = f32::NEG_INFINITY;
        let mut output = vec![1.0f32; B];
        c.process(&input, &mut output, 1.0, [1.0, 1.0]);
        assert!(output.iter().all(|&v| v == 0.0 && v.is_finite()));
    }
}
