//! The DSP's convolution, computed on the CPU.
//!
//! The title hands over each impulse response already in the coprocessor's
//! layout. Read from the responses the retail title passes to `XDspActivate`
//! (every block below checked against its neighbours): blocks of 2048 floats,
//! each the unscaled 2048-point FFT of a 2048-sample window of the response
//! that starts one block (1024 samples) before that block's own 1024 samples
//! (window k covers samples (k-1)*1024 .. (k+1)*1024, zeros before 0). The
//! bins are interleaved re/im, 0 to 1023 in natural order; bin 0's imaginary
//! slot is 0 (the Nyquist bin is not kept). A last block that starts with
//! the word 0xFFFFACE1 holds the hardware's schedule and is not response data.
//!
//! With windows like that, an input block zero-padded to 2048 samples and
//! multiplied with window k gives, in the second half of the inverse FFT,
//! that block's part of the output k blocks later: each output block is the
//! second half of IFFT(sum over k of X[t-k] * H[k]) / 2048. How the hardware
//! scales its result is not known; `dsp::GAIN` (`VICTORY_DSP_GAIN`) makes up
//! for it.
//!
//! Half-size 1024-point R2C/C2R FFT, 32-byte aligned `Spectrum`, and
//! runtime-dispatched AVX2+FMA 16-bin unrolled CMAC adapted from LarpCity /
//! larp-main (`crates/larp-hle/src/modules/dsp/convolution.rs`,
//! GPL-3.0-or-later), preserving VIctory's silence short-circuit, trailing
//! zero IR trimming, non-finite sanitization, and `VICTORY_DSP_GAIN` ramp.

use super::fft::{
    CFFT_HALF, FFT_SIZE, HALF_BINS, Spectrum, bit_reverse_swap, c2r_pack, fft_plan, fft1024,
    pack_zero_padded_input, r2c_unpack,
};

pub(super) const B: usize = 1024;
const N: usize = FFT_SIZE;
const TRAILER: u32 = 0xFFFF_ACE1;

#[inline(always)]
fn ring_slot(head: usize, len: usize, delay: usize) -> usize {
    debug_assert!(head < len && delay < len);
    if head >= delay {
        head - delay
    } else {
        head + len - delay
    }
}

#[inline(always)]
fn ring_next(head: usize, len: usize) -> usize {
    debug_assert!(head < len);
    if head + 1 == len { 0 } else { head + 1 }
}

/// Scalar initial complex multiply: `dst = x * h` over `HALF_BINS`.
#[inline]
fn cmul_init_scalar(dst: &mut Spectrum, x: &Spectrum, h: &Spectrum) {
    for b in 0..HALF_BINS {
        dst.re[b] = x.re[b] * h.re[b] - x.im[b] * h.im[b];
        dst.im[b] = x.re[b] * h.im[b] + x.im[b] * h.re[b];
    }
}

/// Scalar complex multiply-accumulate: `dst += x * h` over `HALF_BINS`.
#[inline]
fn cmac_accumulate_scalar(dst: &mut Spectrum, x: &Spectrum, h: &Spectrum) {
    for b in 0..HALF_BINS {
        dst.re[b] += x.re[b] * h.re[b] - x.im[b] * h.im[b];
        dst.im[b] += x.re[b] * h.im[b] + x.im[b] * h.re[b];
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn cmul_init_avx2(dst: &mut Spectrum, x: &Spectrum, h: &Spectrum) {
    use std::arch::x86_64::*;
    const _: () = assert!(HALF_BINS.is_multiple_of(16));
    let (dre, dim) = (dst.re.as_mut_ptr(), dst.im.as_mut_ptr());
    let (xre, xim) = (x.re.as_ptr(), x.im.as_ptr());
    let (hre, him) = (h.re.as_ptr(), h.im.as_ptr());
    let mut i = 0usize;
    // SAFETY: `Spectrum` is `#[repr(C, align(32))]` with `HALF_BINS == 1024`
    // (multiple of 16), so every aligned 8-float load/store is in bounds.
    unsafe {
        while i < HALF_BINS {
            let xr0 = _mm256_load_ps(xre.add(i));
            let xi0 = _mm256_load_ps(xim.add(i));
            let hr0 = _mm256_load_ps(hre.add(i));
            let hi0 = _mm256_load_ps(him.add(i));

            let xr1 = _mm256_load_ps(xre.add(i + 8));
            let xi1 = _mm256_load_ps(xim.add(i + 8));
            let hr1 = _mm256_load_ps(hre.add(i + 8));
            let hi1 = _mm256_load_ps(him.add(i + 8));

            let re0 = _mm256_fmsub_ps(xr0, hr0, _mm256_mul_ps(xi0, hi0));
            let im0 = _mm256_fmadd_ps(xr0, hi0, _mm256_mul_ps(xi0, hr0));
            let re1 = _mm256_fmsub_ps(xr1, hr1, _mm256_mul_ps(xi1, hi1));
            let im1 = _mm256_fmadd_ps(xr1, hi1, _mm256_mul_ps(xi1, hr1));

            _mm256_store_ps(dre.add(i), re0);
            _mm256_store_ps(dim.add(i), im0);
            _mm256_store_ps(dre.add(i + 8), re1);
            _mm256_store_ps(dim.add(i + 8), im1);
            i += 16;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn cmac_accumulate_avx2(dst: &mut Spectrum, x: &Spectrum, h: &Spectrum) {
    use std::arch::x86_64::*;
    const _: () = assert!(HALF_BINS.is_multiple_of(16));
    let (dre, dim) = (dst.re.as_mut_ptr(), dst.im.as_mut_ptr());
    let (xre, xim) = (x.re.as_ptr(), x.im.as_ptr());
    let (hre, him) = (h.re.as_ptr(), h.im.as_ptr());
    let mut i = 0usize;
    // SAFETY: `Spectrum` is `#[repr(C, align(32))]` with `HALF_BINS == 1024`
    // (multiple of 16), so every aligned 8-float load/store is in bounds.
    unsafe {
        while i < HALF_BINS {
            let mut ar0 = _mm256_load_ps(dre.add(i));
            let mut ai0 = _mm256_load_ps(dim.add(i));
            let xr0 = _mm256_load_ps(xre.add(i));
            let xi0 = _mm256_load_ps(xim.add(i));
            let hr0 = _mm256_load_ps(hre.add(i));
            let hi0 = _mm256_load_ps(him.add(i));

            let mut ar1 = _mm256_load_ps(dre.add(i + 8));
            let mut ai1 = _mm256_load_ps(dim.add(i + 8));
            let xr1 = _mm256_load_ps(xre.add(i + 8));
            let xi1 = _mm256_load_ps(xim.add(i + 8));
            let hr1 = _mm256_load_ps(hre.add(i + 8));
            let hi1 = _mm256_load_ps(him.add(i + 8));

            ar0 = _mm256_fmadd_ps(xr0, hr0, ar0);
            ar0 = _mm256_fnmadd_ps(xi0, hi0, ar0);
            ai0 = _mm256_fmadd_ps(xr0, hi0, ai0);
            ai0 = _mm256_fmadd_ps(xi0, hr0, ai0);

            ar1 = _mm256_fmadd_ps(xr1, hr1, ar1);
            ar1 = _mm256_fnmadd_ps(xi1, hi1, ar1);
            ai1 = _mm256_fmadd_ps(xr1, hi1, ai1);
            ai1 = _mm256_fmadd_ps(xi1, hr1, ai1);

            _mm256_store_ps(dre.add(i), ar0);
            _mm256_store_ps(dim.add(i), ai0);
            _mm256_store_ps(dre.add(i + 8), ar1);
            _mm256_store_ps(dim.add(i + 8), ai1);
            i += 16;
        }
    }
}

#[inline(always)]
fn has_avx2_fma() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// One mono convolution stream's state.
pub(super) struct Convolver {
    /// The response's windows: `parts` 32-byte aligned 1024-bin spectra.
    ir_partitions: Vec<Spectrum>,
    parts: usize,
    /// The last `parts` input spectra, a ring; `head` is the next slot to write.
    ring: Vec<Spectrum>,
    head: usize,
    /// Input blocks in a row that were silent: once the ring holds only
    /// silence, the output is silence without any arithmetic.
    quiet: usize,
    /// Pre-allocated 1024-point complex FFT working buffer (32-byte aligned).
    fft_buf: Box<Spectrum>,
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
        let mut ir_partitions = Vec::with_capacity(parts);
        for k in 0..blocks {
            let block = &ir[k * N..(k + 1) * N];
            let mut spec = Spectrum::ZERO;
            for bin in 0..HALF_BINS {
                let (r, i) = (block[2 * bin], block[2 * bin + 1]);
                // A non-finite value is not response data; leave it out.
                spec.re[bin] = if r.is_finite() { r } else { 0.0 };
                spec.im[bin] = if i.is_finite() { i } else { 0.0 };
            }
            ir_partitions.push(spec);
        }
        if ir_partitions.is_empty() {
            ir_partitions.push(Spectrum::ZERO);
        }
        Some(Self {
            ir_partitions,
            parts,
            ring: vec![Spectrum::ZERO; parts],
            head: 0,
            quiet: usize::MAX,
            fft_buf: Box::new(Spectrum::ZERO),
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
        let plan = fft_plan();
        if silent {
            self.ring[head].re.fill(0.0);
            self.ring[head].im.fill(0.0);
            if self.quiet >= self.parts {
                self.head = ring_next(head, self.parts);
                output[..B].fill(0.0);
                return;
            }
        } else {
            // A sample that is not finite is silence: once in the spectra ring
            // it would turn every output sample to NaN for as many blocks as
            // the response has partitions.
            let mut clean = [0.0f32; B];
            for (c, &s) in clean.iter_mut().zip(&input[..B]) {
                *c = if s.is_finite() { s } else { 0.0 };
            }
            pack_zero_padded_input(&clean, &mut self.fft_buf, plan);
            fft1024::<false, true>(&mut self.fft_buf, plan);
            r2c_unpack(&self.fft_buf, &mut self.ring[head], plan);
        }

        let n = self.parts;
        #[cfg(target_arch = "x86_64")]
        if has_avx2_fma() {
            // SAFETY: runtime AVX2 + FMA feature check succeeded above.
            unsafe {
                cmul_init_avx2(&mut self.fft_buf, &self.ring[head], &self.ir_partitions[0]);
                for k in 1..n {
                    let x_part = &self.ring[ring_slot(head, n, k)];
                    let ir_part = &self.ir_partitions[k];
                    cmac_accumulate_avx2(&mut self.fft_buf, x_part, ir_part);
                }
            }
        } else {
            cmul_init_scalar(&mut self.fft_buf, &self.ring[head], &self.ir_partitions[0]);
            for k in 1..n {
                let x_part = &self.ring[ring_slot(head, n, k)];
                let ir_part = &self.ir_partitions[k];
                cmac_accumulate_scalar(&mut self.fft_buf, x_part, ir_part);
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            cmul_init_scalar(&mut self.fft_buf, &self.ring[head], &self.ir_partitions[0]);
            for k in 1..n {
                let x_part = &self.ring[ring_slot(head, n, k)];
                let ir_part = &self.ir_partitions[k];
                cmac_accumulate_scalar(&mut self.fft_buf, x_part, ir_part);
            }
        }
        self.head = ring_next(head, n);

        // Enforce real DC bin before C2R pack & 1024-pt inverse FFT.
        self.fft_buf.im[0] = 0.0;
        c2r_pack(&mut self.fft_buf, plan);
        bit_reverse_swap(&mut self.fft_buf, plan);
        fft1024::<true, false>(&mut self.fft_buf, plan);

        // Fused IFFT normalization (`1/N`), DSP gain (`VICTORY_DSP_GAIN`), and
        // per-frame linear gain ramp.
        let base_scale = gain / (N as f32);
        if gains == [1.0, 1.0] {
            for j in 0..CFFT_HALF {
                let i0 = 2 * j;
                output[i0] = self.fft_buf.re[CFFT_HALF + j] * base_scale;
                output[i0 + 1] = self.fft_buf.im[CFFT_HALF + j] * base_scale;
            }
        } else {
            let start = gains[0] * base_scale;
            let step = (gains[1] - gains[0]) * base_scale / (B as f32);
            for j in 0..CFFT_HALF {
                let i0 = 2 * j;
                let i1 = i0 + 1;
                output[i0] = self.fft_buf.re[CFFT_HALF + j] * (start + step * (i0 as f32));
                output[i1] = self.fft_buf.im[CFFT_HALF + j] * (start + step * (i1 as f32));
            }
        }
    }
}

/// Builds a response in the hardware layout from time-domain samples, as
/// the title's responses were found to be laid out.
#[cfg(test)]
pub(super) fn layout(ir: &[f32]) -> Vec<f32> {
    let plan = fft_plan();
    // One window more than the response has blocks: its first half holds the last block.
    let blocks = ir.len().div_ceil(B) + 1;
    let mut out = vec![0f32; (blocks + 1) * N];
    let mut cfft = Box::new(Spectrum::ZERO);
    let mut spec = Box::new(Spectrum::ZERO);
    for k in 0..blocks {
        for j in 0..HALF_BINS {
            let t0 = (k * B + 2 * j) as isize - B as isize;
            let t1 = t0 + 1;
            cfft.re[j] = if t0 >= 0 && (t0 as usize) < ir.len() {
                ir[t0 as usize]
            } else {
                0.0
            };
            cfft.im[j] = if t1 >= 0 && (t1 as usize) < ir.len() {
                ir[t1 as usize]
            } else {
                0.0
            };
        }
        bit_reverse_swap(&mut cfft, plan);
        fft1024::<false, false>(&mut cfft, plan);
        r2c_unpack(&cfft, &mut spec, plan);
        for bin in 0..HALF_BINS {
            out[k * N + 2 * bin] = spec.re[bin];
            out[k * N + 2 * bin + 1] = if bin == 0 { 0.0 } else { spec.im[bin] };
        }
    }
    out[blocks * N] = f32::from_bits(TRAILER);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next_rand_f32(state: &mut u64) -> f32 {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let bits = ((*state >> 40) as u32) as f32 / (1u32 << 24) as f32;
        bits * 2.0 - 1.0
    }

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
    fn convolution_bin_scale_and_gain_ramp() {
        let mut ir = vec![0.0f32; N];
        ir[2 * 4] = 1.0;
        let mut conv = Convolver::new(&ir).unwrap();

        let mut input = vec![0.0f32; B];
        input[0] = 1.0;
        let mut output = vec![0.0f32; B];

        conv.process(&input, &mut output, 2.0, [0.25, 0.75]);

        let ifft_scale = 2.0 / (N as f32);
        for (i, &sample) in output.iter().enumerate() {
            let n = (B + i) as f32;
            let gain = 0.25 + 0.5 * (i as f32 / B as f32);
            let expected =
                2.0 * (2.0 * std::f32::consts::PI * 4.0 * n / N as f32).cos() * ifft_scale * gain;
            assert!(
                (sample - expected).abs() < 1e-5,
                "sample {i}: got {sample}, expected {expected}"
            );
        }
    }

    #[test]
    fn spectrum_ring_delays_by_partition() {
        let mut ir = vec![0.0f32; 2 * N];
        ir[N + 2 * 4] = 1.0;
        let mut conv = Convolver::new(&ir).unwrap();

        let mut impulse = vec![0.0f32; B];
        impulse[0] = 1.0;
        let zeros = vec![0.0f32; B];
        let mut output = vec![0.0f32; B];

        conv.process(&impulse, &mut output, 2.0, [1.0, 1.0]);
        assert!(output.iter().all(|&s| s.abs() < 1e-6));

        let ifft_scale = 2.0 / (N as f32);
        conv.process(&zeros, &mut output, 2.0, [1.0, 1.0]);
        for (i, &sample) in output.iter().enumerate() {
            let n = (B + i) as f32;
            let expected =
                2.0 * (2.0 * std::f32::consts::PI * 4.0 * n / N as f32).cos() * ifft_scale;
            assert!(
                (sample - expected).abs() < 1e-5,
                "delayed sample {i}: got {sample}, expected {expected}"
            );
        }

        conv.process(&zeros, &mut output, 2.0, [1.0, 1.0]);
        assert!(output.iter().all(|&s| s.abs() < 1e-6));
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

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn avx2_cmul_and_cmac_match_scalar() {
        if !has_avx2_fma() {
            return;
        }
        let mut rng = 0x1234_5678_9ABC_DEF0_u64;
        let mut x0 = Spectrum::ZERO;
        let mut h0 = Spectrum::ZERO;
        let mut x1 = Spectrum::ZERO;
        let mut h1 = Spectrum::ZERO;
        for b in 0..HALF_BINS {
            x0.re[b] = next_rand_f32(&mut rng);
            x0.im[b] = next_rand_f32(&mut rng);
            h0.re[b] = next_rand_f32(&mut rng);
            h0.im[b] = next_rand_f32(&mut rng);
            x1.re[b] = next_rand_f32(&mut rng);
            x1.im[b] = next_rand_f32(&mut rng);
            h1.re[b] = next_rand_f32(&mut rng);
            h1.im[b] = next_rand_f32(&mut rng);
        }
        let mut scalar = Spectrum::ZERO;
        let mut avx2 = Spectrum::ZERO;
        cmul_init_scalar(&mut scalar, &x0, &h0);
        cmac_accumulate_scalar(&mut scalar, &x1, &h1);
        // SAFETY: checked `has_avx2_fma()` above.
        unsafe {
            cmul_init_avx2(&mut avx2, &x0, &h0);
            cmac_accumulate_avx2(&mut avx2, &x1, &h1);
        }
        for b in 0..HALF_BINS {
            assert!(
                (scalar.re[b] - avx2.re[b]).abs() < 1e-5,
                "re mismatch at bin {b}: scalar={} avx2={}",
                scalar.re[b],
                avx2.re[b]
            );
            assert!(
                (scalar.im[b] - avx2.im[b]).abs() < 1e-5,
                "im mismatch at bin {b}: scalar={} avx2={}",
                scalar.im[b],
                avx2.im[b]
            );
        }
    }
}
