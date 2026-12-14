//! Property-based tests for `plugins-spatial`:
//! - `validate_interleaved_io` and `validate_interleaved_in_place` buffer contracts
//! - `nupc::plan_partitions` contiguous power-of-two IR coverage
//! - `NupcEngine` / `NupcKernel` mathematical equivalence with direct time-domain convolution
//!   across uniform, non-uniform, two-tier, direct-head (zero-latency), and phase-shifted engines
//! - `NupcEngine::new_unit_delay`, linearity, reset determinism, and block-partitioning invariance

use plugins_spatial::nupc::{NupcEngine, NupcKernel, plan_partitions};
use plugins_spatial::{
    InterleavedBufferSizes, validate_interleaved_in_place, validate_interleaved_io,
};
use proptest::prelude::*;

fn direct_convolve(input: &[f32], ir: &[f32]) -> Vec<f32> {
    let mut output = vec![0.0_f64; input.len()];
    for (n, out) in output.iter_mut().enumerate() {
        let mut sum = 0.0_f64;
        for (k, &h) in ir.iter().enumerate() {
            if k <= n {
                sum += f64::from(h) * f64::from(input[n - k]);
            }
        }
        *out = sum;
    }
    output.into_iter().map(|v| v as f32).collect()
}

fn small_signal(min_len: usize, max_len: usize) -> impl Strategy<Value = Vec<f32>> {
    prop::collection::vec(-1.0_f32..=1.0_f32, min_len..=max_len)
}

fn min_block_strategy() -> impl Strategy<Value = usize> {
    prop_oneof![Just(16_usize), Just(32_usize), Just(64_usize)]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// INVARIANT: `validate_interleaved_io` accepts iff neither frame*channel product
    /// overflows and both buffers are at least as large as required.
    #[test]
    fn interleaved_io_validation_contract(
        num_frames in 0_usize..=1024,
        in_ch in 0_usize..=16,
        out_ch in 0_usize..=16,
        in_extra in -4_isize..=16,
        out_extra in -4_isize..=16,
    ) {
        let req_in = num_frames * in_ch;
        let req_out = num_frames * out_ch;
        let in_len = req_in.saturating_add_signed(in_extra);
        let out_len = req_out.saturating_add_signed(out_extra);

        let res = validate_interleaved_io("test", num_frames, in_ch, out_ch, in_len, out_len);
        if in_len >= req_in && out_len >= req_out {
            prop_assert_eq!(
                res,
                Ok(InterleavedBufferSizes {
                    input_samples: req_in,
                    output_samples: req_out,
                })
            );
        } else {
            prop_assert!(res.is_err());
        }
    }

    /// INVARIANT: `validate_interleaved_io` and `validate_interleaved_in_place`
    /// reject integer overflow cleanly without panicking.
    #[test]
    fn interleaved_validation_rejects_overflow(channels in 2_usize..=64) {
        let frames = usize::MAX / channels + 1;
        prop_assert!(validate_interleaved_io("test", frames, channels, 1, usize::MAX, usize::MAX).is_err());
        prop_assert!(validate_interleaved_io("test", frames, 1, channels, usize::MAX, usize::MAX).is_err());
        prop_assert!(validate_interleaved_in_place("test", frames, channels, usize::MAX).is_err());
    }

    /// INVARIANT: `validate_interleaved_in_place` returns `Ok(num_frames * channels)`
    /// iff `buffer_len >= num_frames * channels`.
    #[test]
    fn interleaved_in_place_validation_contract(
        num_frames in 0_usize..=1024,
        channels in 0_usize..=16,
        extra in -4_isize..=16,
    ) {
        let req = num_frames * channels;
        let buf_len = req.saturating_add_signed(extra);
        let res = validate_interleaved_in_place("test", num_frames, channels, buf_len);
        if buf_len >= req {
            prop_assert_eq!(res, Ok(req));
        } else {
            prop_assert!(res.is_err());
        }
    }

    /// INVARIANT: `plan_partitions` produces a contiguous, monotonically non-decreasing
    /// power-of-two schedule covering `[0, ir_length)` with `fft_size == 2 * block_size`.
    #[test]
    fn plan_partitions_covers_ir_contiguously(
        ir_length in 0_usize..=16_384,
        min_block in prop_oneof![Just(16_usize), Just(32), Just(64), Just(128), Just(256)],
    ) {
        let specs = plan_partitions(ir_length, min_block);
        if ir_length == 0 {
            prop_assert!(specs.is_empty());
            return Ok(());
        }

        prop_assert!(!specs.is_empty());
        let mut cursor = 0_usize;
        let mut prev_block = min_block;
        for spec in &specs {
            prop_assert_eq!(spec.offset, cursor);
            prop_assert!(spec.count > 0);
            prop_assert!(spec.block_size >= prev_block);
            prop_assert!(spec.block_size.is_power_of_two());
            prop_assert_eq!(spec.fft_size, spec.block_size * 2);
            cursor += spec.count * spec.block_size;
            prev_block = spec.block_size;
        }
        prop_assert!(cursor >= ir_length);
        // The last partition cannot be completely past ir_length.
        let last = specs.last().unwrap();
        prop_assert!(cursor - last.block_size < ir_length);
    }

    /// INVARIANT: `NupcEngine::new` matches exact direct time-domain convolution
    /// shifted by `latency_samples() == min_block`.
    #[test]
    fn nupc_matches_direct_convolution(
        ir in small_signal(1, 200),
        input in small_signal(1, 180),
        min_block in min_block_strategy(),
    ) {
        let mut engine = NupcEngine::new(&ir, min_block);
        prop_assert_eq!(engine.latency_samples(), min_block);
        prop_assert_eq!(engine.head_taps(), 0);

        let total = input.len() + min_block;
        let mut padded_in = input.clone();
        padded_in.resize(total, 0.0);
        let mut out = vec![0.0_f32; total];
        engine.process_block(&padded_in, &mut out);

        prop_assert!(out.iter().all(|v| v.is_finite()));

        let expected = direct_convolve(&input, &ir);
        for (i, (&actual, &want)) in out[min_block..min_block + input.len()]
            .iter()
            .zip(&expected)
            .enumerate()
        {
            prop_assert!(
                (actual - want).abs() < 2e-3,
                "sample {i}: actual={actual}, expected={want} (ir_len={}, min_block={min_block})",
                ir.len()
            );
        }
    }

    /// INVARIANT: `NupcEngine::new_with_head` has zero latency when `head_taps > 0`
    /// and matches direct convolution sample-for-sample with no delay.
    #[test]
    fn nupc_with_head_zero_latency_matches_direct_convolution(
        ir in small_signal(1, 200),
        input in small_signal(1, 160),
        min_block in min_block_strategy(),
        head_taps in 1_usize..=64,
    ) {
        let mut engine = NupcEngine::new_with_head(&ir, min_block, head_taps);
        prop_assert_eq!(engine.latency_samples(), 0);
        prop_assert_eq!(engine.head_taps(), head_taps.min(ir.len()));

        let mut out = vec![0.0_f32; input.len()];
        engine.process_block(&input, &mut out);
        prop_assert!(out.iter().all(|v| v.is_finite()));

        let expected = direct_convolve(&input, &ir);
        for (i, (&actual, &want)) in out.iter().zip(&expected).enumerate() {
            prop_assert!(
                (actual - want).abs() < 2e-3,
                "head sample {i}: actual={actual}, expected={want} (ir_len={}, head_taps={head_taps})",
                ir.len()
            );
        }
    }

    /// INVARIANT: `NupcKernel::new_two_tier` matches exact direct convolution
    /// shifted by `min_block` for any valid `tail_block = k * min_block`.
    #[test]
    fn nupc_two_tier_matches_direct_convolution(
        ir in small_signal(1, 240),
        input in small_signal(1, 160),
        min_block in prop_oneof![Just(16_usize), Just(32_usize)],
        tail_mult in 1_usize..=4,
    ) {
        let tail_block = min_block * tail_mult;
        let kernel = NupcKernel::new_two_tier(&ir, min_block, tail_block);
        let mut engine = kernel.instantiate();
        prop_assert_eq!(engine.latency_samples(), min_block);

        let total = input.len() + min_block;
        let mut padded_in = input.clone();
        padded_in.resize(total, 0.0);
        let mut out = vec![0.0_f32; total];
        engine.process_block(&padded_in, &mut out);
        prop_assert!(out.iter().all(|v| v.is_finite()));

        let expected = direct_convolve(&input, &ir);
        for (i, (&actual, &want)) in out[min_block..min_block + input.len()]
            .iter()
            .zip(&expected)
            .enumerate()
        {
            prop_assert!(
                (actual - want).abs() < 2e-3,
                "two-tier sample {i}: actual={actual}, expected={want}"
            );
        }
    }

    /// INVARIANT: Phase-shifted engines share the prepared kernel, preserve absolute
    /// tap timing, match phase-0 output, and reproduce identically after `reset()`.
    #[test]
    fn nupc_phase_shifted_matches_phase_zero_and_resets_cleanly(
        ir in small_signal(1, 160),
        input in small_signal(1, 140),
        min_block in min_block_strategy(),
        phase_count in 1_usize..=8,
        phase_raw in 0_usize..8,
    ) {
        let phase_index = phase_raw % phase_count;
        let kernel = NupcKernel::new(&ir, min_block);
        let mut base = kernel.instantiate();
        let mut shifted = kernel.instantiate_with_phase(phase_index, phase_count);
        prop_assert!(base.shares_ir_kernel_with(&shifted));
        prop_assert_eq!(base.latency_samples(), shifted.latency_samples());

        let mut base_out = vec![0.0_f32; input.len()];
        let mut shifted_out = vec![0.0_f32; input.len()];
        base.process_block(&input, &mut base_out);
        shifted.process_block(&input, &mut shifted_out);

        for (i, (&a, &b)) in base_out.iter().zip(&shifted_out).enumerate() {
            prop_assert!(
                (a - b).abs() < 1e-4,
                "phase mismatch at {i}: base={a}, shifted={b} (phase {phase_index}/{phase_count})"
            );
        }

        // Reset restores the exact phase and produces bit-identical output on re-run.
        shifted.reset();
        let mut rerun = vec![0.0_f32; input.len()];
        shifted.process_block(&input, &mut rerun);
        prop_assert_eq!(rerun, shifted_out);
    }

    /// INVARIANT: `NupcEngine::new_unit_delay` is a bit-exact delay line of length
    /// `delay_samples` and resets cleanly to zero history.
    #[test]
    fn unit_delay_is_bit_exact_and_resets(
        delay in 0_usize..=128,
        input in small_signal(1, 160),
    ) {
        let mut engine = NupcEngine::new_unit_delay(delay);
        prop_assert_eq!(engine.latency_samples(), delay);
        prop_assert_eq!(engine.largest_block_size(), 0);
        prop_assert!(!engine.has_distributed_tail());

        let total = input.len() + delay;
        let mut padded = input.clone();
        padded.resize(total, 0.0);
        let mut out = vec![0.0_f32; total];
        engine.process_block(&padded, &mut out);

        prop_assert!(out[..delay].iter().all(|&s| s == 0.0));
        prop_assert_eq!(&out[delay..delay + input.len()], input.as_slice());

        engine.reset();
        let mut rerun = vec![0.0_f32; total];
        engine.process_block(&padded, &mut rerun);
        prop_assert_eq!(rerun, out);
    }

    /// INVARIANT: NUPC convolution is linear (superposition) and independent of
    /// callback block partitioning.
    #[test]
    fn nupc_linearity_and_chunking_invariance(
        ir in small_signal(1, 100),
        x1 in small_signal(64, 128),
        a in -1.5_f32..=1.5_f32,
        b in -1.5_f32..=1.5_f32,
        chunk_sizes in prop::collection::vec(1_usize..=37, 1..=8),
    ) {
        let len = x1.len();
        let x2: Vec<f32> = x1.iter().rev().copied().collect();
        let combined: Vec<f32> = x1.iter().zip(&x2).map(|(&u, &v)| a * u + b * v).collect();

        let kernel = NupcKernel::new(&ir, 32);
        let mut e1 = kernel.instantiate();
        let mut e2 = kernel.instantiate();
        let mut e_comb = kernel.instantiate();
        let mut e_chunked = kernel.instantiate();

        let mut y1 = vec![0.0_f32; len];
        let mut y2 = vec![0.0_f32; len];
        let mut y_comb = vec![0.0_f32; len];
        e1.process_block(&x1, &mut y1);
        e2.process_block(&x2, &mut y2);
        e_comb.process_block(&combined, &mut y_comb);

        for i in 0..len {
            let expected = a * y1[i] + b * y2[i];
            prop_assert!(
                (y_comb[i] - expected).abs() < 2e-3,
                "linearity error at {i}: got {}, expected {expected}",
                y_comb[i]
            );
        }

        // Chunked processing matches whole-block processing bit-for-bit.
        let mut y_chunked = vec![0.0_f32; len];
        let mut pos = 0;
        let mut idx = 0;
        while pos < len {
            let step = chunk_sizes[idx % chunk_sizes.len()].min(len - pos);
            e_chunked.process_block(&combined[pos..pos + step], &mut y_chunked[pos..pos + step]);
            pos += step;
            idx += 1;
        }
        prop_assert_eq!(y_chunked, y_comb);
    }
}
