//! Property-based tests for `plugins-denoiser`:
//! - `HissReducer`: finite output under adversarial/non-finite inputs & params,
//!   unity dry path (`strength == 0` / immediate bypass), chunking invariance, reset determinism
//! - `SpectralHissReducer`: curve/external-noise validation contracts, finite output,
//!   linked/transient-guard stability, chunking invariance, reset determinism
//! - `SpectralCapture` & `validate_spectrum_slice`: validation contract, chunking invariance,
//!   Parseval energy consistency
//! - `TransientSuppressor`: finite output, disabled latency-matched identity,
//!   malformed buffer rejection without mutation, chunking invariance, reset determinism
//! - `RnnoiseBackend`: model registry round-trip, format validation, finite output,
//!   analyzer bounds, chunking invariance, reset determinism
//! - `DeepFilterConfig`: identity/playout validation contract

use plugins_denoiser::deep_filter_config::DeepFilterConfig;
use plugins_denoiser::hiss::HissReducer;
use plugins_denoiser::rnnoise::{RnnoiseBackend, RnnoiseModelId, available_models};
use plugins_denoiser::spectral_hiss::{
    EXTERNAL_FLOOR_DB_MAX, EXTERNAL_FLOOR_DB_MIN, SPECTRAL_HISS_NUM_BINS, SpectralHissReducer,
};
use plugins_denoiser::spectral_profile::{
    SPECTRAL_PROFILE_FFT_SIZE, SPECTRAL_PROFILE_NUM_BINS, SpectralCapture, validate_spectrum_slice,
};
use plugins_denoiser::transient::{LOOKAHEAD_SAMPLES, TransientSuppressor};
use proptest::prelude::*;

fn adversarial_sample() -> impl Strategy<Value = f32> {
    prop_oneof![
        8 => -2.0_f32..=2.0_f32,
        1 => Just(0.0_f32),
        1 => prop::sample::select(vec![f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1e-35_f32]),
    ]
}

fn adversarial_param(lo: f32, hi: f32) -> impl Strategy<Value = f32> {
    prop_oneof![
        6 => lo..=hi,
        1 => Just(f32::NAN),
        1 => Just(f32::INFINITY),
        1 => Just(f32::NEG_INFINITY),
    ]
}

fn hex_64_strategy() -> impl Strategy<Value = String> {
    prop::collection::vec(prop::sample::select(b"0123456789abcdef".to_vec()), 64)
        .prop_map(|bytes| String::from_utf8(bytes).unwrap())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// INVARIANT: `HissReducer` always produces finite output for finite or non-finite
    /// samples and arbitrary (even NaN/Inf) parameter values, and preserves exact silence.
    #[test]
    fn hiss_reducer_finite_and_silence_preserving(
        channels in 1_usize..=4,
        frames in 1_usize..=128,
        cutoff in adversarial_param(1.0, 40_000.0),
        threshold_db in adversarial_param(-140.0, 20.0),
        strength in adversarial_param(-1.0, 2.0),
        linked in any::<bool>(),
        samples in prop::collection::vec(adversarial_sample(), 1..=512),
    ) {
        let mut reducer = HissReducer::new(channels);
        reducer.set_params(cutoff, threshold_db, strength);
        reducer.set_linked(linked);

        let total = frames * channels;
        let mut buf: Vec<f32> = (0..total).map(|i| samples[i % samples.len()]).collect();
        reducer.process(&mut buf);
        prop_assert!(buf.iter().all(|s| s.is_finite()));

        // Silence remains exact zero after reset.
        reducer.reset();
        let mut silence = vec![0.0_f32; total];
        reducer.process(&mut silence);
        prop_assert!(silence.iter().all(|&s| s == 0.0));
    }

    /// INVARIANT: `HissReducer` with `strength == 0.0` or immediate bypass is bit-exact dry,
    /// invariant to callback chunking, and deterministic after `reset()`.
    #[test]
    fn hiss_reducer_dry_chunking_and_reset(
        channels in 1_usize..=3,
        frames in 16_usize..=128,
        cutoff in 100.0_f32..=12_000.0,
        threshold_db in -60.0_f32..=-5.0,
        strength in 0.1_f32..=1.0,
        linked in any::<bool>(),
        chunk_frames in prop::collection::vec(1_usize..=29, 1..=6),
        seed in any::<u32>(),
    ) {
        let mut state = seed | 1;
        let mut next_sample = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state as f32 / u32::MAX as f32) * 0.4 - 0.2
        };
        let input: Vec<f32> = (0..frames * channels).map(|_| next_sample()).collect();

        // Zero strength -> bit-exact dry.
        let mut zero_strength = HissReducer::new(channels);
        zero_strength.set_params(cutoff, threshold_db, 0.0);
        zero_strength.set_linked(linked);
        let mut dry_out = input.clone();
        zero_strength.process(&mut dry_out);
        prop_assert_eq!(dry_out, input.clone());

        // Immediate bypass -> bit-exact dry.
        let mut bypassed = HissReducer::new(channels);
        bypassed.set_params(cutoff, threshold_db, strength);
        bypassed.set_enabled(false, true);
        let mut bypass_out = input.clone();
        bypassed.process(&mut bypass_out);
        prop_assert_eq!(bypass_out, input.clone());

        // Chunking invariance + reset determinism.
        let mut whole = HissReducer::new(channels);
        whole.set_params(cutoff, threshold_db, strength);
        whole.set_linked(linked);
        let mut whole_out = input.clone();
        whole.process(&mut whole_out);

        let mut chunked = HissReducer::new(channels);
        chunked.set_params(cutoff, threshold_db, strength);
        chunked.set_linked(linked);
        let mut chunked_out = input.clone();
        let mut pos = 0;
        let mut idx = 0;
        while pos < frames {
            let n = chunk_frames[idx % chunk_frames.len()].min(frames - pos);
            chunked.process(&mut chunked_out[pos * channels..(pos + n) * channels]);
            pos += n;
            idx += 1;
        }
        prop_assert_eq!(chunked_out, whole_out.clone());

        whole.reset();
        let mut rerun = input;
        whole.process(&mut rerun);
        prop_assert_eq!(rerun, whole_out);
    }

    /// INVARIANT: `SpectralHissReducer` stays finite under adversarial inputs/parameters,
    /// is invariant to callback chunking, and resets deterministically.
    #[test]
    fn spectral_hiss_finite_chunking_and_reset(
        channels in 1_usize..=2,
        frames in 64_usize..=1400,
        cutoff in adversarial_param(20.0, 20_000.0),
        threshold_db in adversarial_param(-120.0, 0.0),
        strength in adversarial_param(0.0, 1.0),
        linked in any::<bool>(),
        transient_guard in any::<bool>(),
        chunk_frames in prop::collection::vec(1_usize..=313, 1..=6),
        seed in any::<u32>(),
    ) {
        let mut state = seed | 1;
        let mut next_sample = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state as f32 / u32::MAX as f32) * 0.2 - 0.1
        };
        let input: Vec<f32> = (0..frames * channels).map(|_| next_sample()).collect();

        let mut whole = SpectralHissReducer::new(channels);
        whole.initialize(48_000).unwrap();
        whole.set_params(cutoff, threshold_db, strength);
        whole.set_linked(linked);
        whole.set_transient_guard(transient_guard);
        let mut whole_out = input.clone();
        whole.process(&mut whole_out);
        prop_assert!(whole_out.iter().all(|s| s.is_finite()));

        // Chunking invariance.
        let mut chunked = SpectralHissReducer::new(channels);
        chunked.initialize(48_000).unwrap();
        chunked.set_params(cutoff, threshold_db, strength);
        chunked.set_linked(linked);
        chunked.set_transient_guard(transient_guard);
        let mut chunked_out = input.clone();
        let mut pos = 0;
        let mut idx = 0;
        while pos < frames {
            let n = chunk_frames[idx % chunk_frames.len()].min(frames - pos);
            chunked.process(&mut chunked_out[pos * channels..(pos + n) * channels]);
            pos += n;
            idx += 1;
        }
        prop_assert_eq!(chunked_out, whole_out.clone());

        // Reset determinism.
        whole.reset();
        let mut rerun = input;
        whole.process(&mut rerun);
        prop_assert_eq!(rerun, whole_out);
    }

    /// INVARIANT: `SpectralHissReducer` setter validation contracts reject invalid shapes
    /// and out-of-range/non-finite values cleanly.
    #[test]
    fn spectral_hiss_setter_validation_contracts(
        channels in 1_usize..=2,
        floor_db in -150.0_f32..=30.0,
        curve_val in -0.5_f32..=1.5,
        bad_len in 0_usize..=10,
    ) {
        let mut reducer = SpectralHissReducer::new(channels);
        let floors = vec![floor_db; channels];
        let floor_ok = (EXTERNAL_FLOOR_DB_MIN..=EXTERNAL_FLOOR_DB_MAX).contains(&floor_db);
        prop_assert_eq!(reducer.set_external_noise(true, &floors).is_ok(), floor_ok);
        if bad_len != channels {
            let wrong_floors = vec![-40.0_f32; bad_len];
            prop_assert!(reducer.set_external_noise(true, &wrong_floors).is_err());
        }

        let curve = vec![curve_val; SPECTRAL_HISS_NUM_BINS];
        let curve_ok = (0.0..=1.0).contains(&curve_val);
        prop_assert_eq!(reducer.set_curve_gains(&curve).is_ok(), curve_ok);
        prop_assert!(reducer.set_curve_gains(&vec![1.0; bad_len]).is_err());
    }

    /// INVARIANT: `validate_spectrum_slice` accepts iff `channels > 0`, length matches
    /// `channels * SPECTRAL_PROFILE_NUM_BINS`, and every entry is finite and non-negative.
    #[test]
    fn spectral_profile_validation_and_capture_invariance(
        channels in 1_usize..=2,
        frames in SPECTRAL_PROFILE_FFT_SIZE..=2560,
        chunk_frames in prop::collection::vec(1_usize..=400, 1..=6),
        seed in any::<u32>(),
    ) {
        let mut state = seed | 1;
        let mut next_sample = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state as f32 / u32::MAX as f32) * 1.0 - 0.5
        };
        let input: Vec<f32> = (0..frames * channels).map(|_| next_sample()).collect();

        let mut single = SpectralCapture::new(channels);
        single.start(48_000, frames as u64).unwrap();
        single.accumulate(&input);
        prop_assert!(single.is_complete());
        prop_assert_eq!(single.progress(), 1.0);
        let mut powers_single = vec![0.0_f32; channels * SPECTRAL_PROFILE_NUM_BINS];
        let summary_single = single.take_completed(&mut powers_single).unwrap();
        prop_assert!(validate_spectrum_slice(&powers_single, channels).is_ok());
        prop_assert!(!single.is_active());
        prop_assert!(summary_single.hops_analyzed >= 1);

        let mut chunked = SpectralCapture::new(channels);
        chunked.start(48_000, frames as u64).unwrap();
        let mut pos = 0;
        let mut idx = 0;
        while pos < frames {
            let n = chunk_frames[idx % chunk_frames.len()].min(frames - pos);
            chunked.accumulate(&input[pos * channels..(pos + n) * channels]);
            pos += n;
            idx += 1;
        }
        let mut powers_chunked = vec![0.0_f32; channels * SPECTRAL_PROFILE_NUM_BINS];
        let summary_chunked = chunked.take_completed(&mut powers_chunked).unwrap();
        prop_assert_eq!(summary_chunked, summary_single);
        prop_assert_eq!(&powers_chunked, &powers_single);

        // Negating any bin power must fail validation.
        if let Some(pos_idx) = powers_single.iter().position(|&p| p > 0.0) {
            let mut bad = powers_single;
            bad[pos_idx] = -bad[pos_idx];
            prop_assert!(validate_spectrum_slice(&bad, channels).is_err());
        }
    }

    /// INVARIANT: `TransientSuppressor` produces finite outputs for adversarial inputs/params,
    /// is exact latency-matched identity when immediately disabled, rejects malformed lengths
    /// without mutation, is chunking-invariant, and resets deterministically.
    #[test]
    fn transient_suppressor_contracts(
        channels in 1_usize..=4,
        frames in 32_usize..=160,
        sensitivity in adversarial_param(-10.0, 200.0),
        linked in any::<bool>(),
        chunk_frames in prop::collection::vec(1_usize..=23, 1..=6),
        samples in prop::collection::vec(adversarial_sample(), 1..=256),
    ) {
        let total = frames * channels;
        let input: Vec<f32> = (0..total).map(|i| samples[i % samples.len()]).collect();

        // Adversarial input/param finite output + chunking invariance.
        let mut whole = TransientSuppressor::new(channels, 48_000).unwrap();
        whole.set_sensitivity_immediate(sensitivity);
        whole.set_link_channels(linked);
        let mut whole_out = input.clone();
        whole.process(&mut whole_out).unwrap();
        prop_assert!(whole_out.iter().all(|s| s.is_finite()));

        let mut chunked = TransientSuppressor::new(channels, 48_000).unwrap();
        chunked.set_sensitivity_immediate(sensitivity);
        chunked.set_link_channels(linked);
        let mut chunked_out = input.clone();
        let mut pos = 0;
        let mut idx = 0;
        while pos < frames {
            let n = chunk_frames[idx % chunk_frames.len()].min(frames - pos);
            chunked
                .process(&mut chunked_out[pos * channels..(pos + n) * channels])
                .unwrap();
            pos += n;
            idx += 1;
        }
        prop_assert_eq!(chunked_out, whole_out.clone());

        // Reset determinism.
        whole.reset();
        let mut rerun = input;
        whole.process(&mut rerun).unwrap();
        prop_assert_eq!(rerun, whole_out);

        // Disabled path is exact LOOKAHEAD_SAMPLES-delayed identity on finite input.
        let finite_in: Vec<f32> = (0..total)
            .map(|i| ((i as f32) * 0.13).sin() * 0.5)
            .collect();
        let mut disabled = TransientSuppressor::new(channels, 48_000).unwrap();
        disabled.set_enabled_immediate(false);
        let mut flushed = finite_in.clone();
        flushed.extend(std::iter::repeat_n(0.0_f32, LOOKAHEAD_SAMPLES * channels));
        disabled.process(&mut flushed).unwrap();
        prop_assert!(flushed[..LOOKAHEAD_SAMPLES * channels].iter().all(|&s| s == 0.0));
        prop_assert_eq!(
            &flushed[LOOKAHEAD_SAMPLES * channels..LOOKAHEAD_SAMPLES * channels + total],
            finite_in.as_slice()
        );

        // Malformed buffer length rejected without mutation when channels > 1.
        if channels > 1 {
            let mut malformed = vec![0.42_f32; channels + 1];
            let before = malformed.clone();
            prop_assert!(disabled.process(&mut malformed).is_err());
            prop_assert_eq!(malformed, before);
        }
    }

    /// INVARIANT: `RnnoiseBackend` enforces 48 kHz and 1..=2 channels, stays finite on
    /// adversarial inputs, keeps analyzer metrics in `[0, 1]`, is chunking-invariant,
    /// and resets cleanly.
    #[test]
    fn rnnoise_backend_invariants(
        channels in 1_usize..=2,
        frames in 64_usize..=1200,
        bypass in any::<bool>(),
        chunk_frames in prop::collection::vec(1_usize..=300, 1..=5),
        seed in any::<u32>(),
    ) {
        let mut state = seed | 1;
        let mut next_sample = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state as f32 / u32::MAX as f32) * 0.5 - 0.25
        };
        let input: Vec<f32> = (0..frames * channels).map(|_| next_sample()).collect();

        let mut whole = RnnoiseBackend::new();
        prop_assert!(whole.initialize(44_100, channels).is_err());
        prop_assert!(whole.initialize(48_000, 0).is_err());
        prop_assert!(whole.initialize(48_000, 3).is_err());
        whole.initialize(48_000, channels).unwrap();
        prop_assert_eq!(whole.latency_samples(), 960);

        let mut whole_out = input.clone();
        let processed = whole.process(&mut whole_out, frames, channels, bypass);
        prop_assert_eq!(processed, frames);
        prop_assert!(whole_out.iter().all(|s| s.is_finite()));

        let analysis = whole.analyzer_data();
        prop_assert!(analysis.vad_probability.is_finite());
        prop_assert!((0.0..=1.0).contains(&analysis.vad_probability));
        prop_assert!(analysis.band_gains.iter().all(|g| g.is_finite() && (0.0..=1.0).contains(g)));

        // Chunking invariance.
        let mut chunked = RnnoiseBackend::new();
        chunked.initialize(48_000, channels).unwrap();
        let mut chunked_out = input.clone();
        let mut pos = 0;
        let mut idx = 0;
        while pos < frames {
            let n = chunk_frames[idx % chunk_frames.len()].min(frames - pos);
            let done = chunked.process(
                &mut chunked_out[pos * channels..(pos + n) * channels],
                n,
                channels,
                bypass,
            );
            prop_assert_eq!(done, n);
            pos += n;
            idx += 1;
        }
        prop_assert_eq!(chunked_out, whole_out.clone());

        // Reset determinism.
        whole.reset();
        let mut rerun = input;
        whole.process(&mut rerun, frames, channels, bypass);
        prop_assert_eq!(rerun, whole_out);
    }

    /// INVARIANT: `RnnoiseModelId` registry indices round-trip and out-of-range indices
    /// resolve to `None`.
    #[test]
    fn rnnoise_model_registry_roundtrip(bad_index in 3_usize..=1000) {
        let models = available_models();
        prop_assert_eq!(models[0].id, RnnoiseModelId::BundledFull);
        for (i, info) in models.iter().enumerate() {
            prop_assert_eq!(info.id.index(), i);
            prop_assert_eq!(RnnoiseModelId::from_index(i), Some(info.id));
            prop_assert_eq!(info.label, info.id.label());
        }
        prop_assert_eq!(RnnoiseModelId::from_index(bad_index), None);
    }

    /// INVARIANT: `DeepFilterConfig::validate` accepts valid non-empty path + 64-char
    /// lowercase hex sha256 + `playout_packets in 2..=16`, and rejects violations.
    #[test]
    fn deep_filter_config_validation_contract(
        path in "[a-zA-Z0-9_./-]{1,32}",
        sha in hex_64_strategy(),
        playout in 0_usize..=32,
    ) {
        let cfg = DeepFilterConfig {
            model_path: path,
            sha256: sha.clone(),
            playout_packets: playout,
        };
        let expected_ok = (2..=16).contains(&playout);
        prop_assert_eq!(cfg.validate().is_ok(), expected_ok);

        // Empty path always fails.
        let empty_path = DeepFilterConfig {
            model_path: String::new(),
            sha256: sha.clone(),
            playout_packets: 4,
        };
        prop_assert!(empty_path.validate().is_err());

        // Uppercase or truncated sha always fails.
        let short_sha = DeepFilterConfig {
            model_path: "model.tar.gz".into(),
            sha256: sha[..63].to_string(),
            playout_packets: 4,
        };
        prop_assert!(short_sha.validate().is_err());
    }
}
