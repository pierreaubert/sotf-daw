//! Property-based tests for `sotf-restoration-mask`:
//! - `DenoisingMask::from_json` hash/schema/coefficient-bound validation
//! - `DenoisingMask::predict` sigmoid output bounds `[0, 1]` and out-of-range feature rejection
//! - `features` causal normalization bounds `[0, 1]^6` and invalid/silence rejection
//! - `DenoisingState` bin accounting (`selected + fallback == source_hops * 513`),
//!   boundary bin fallback, gain bounds `[0.1, 1.0]`, draining freeze, and reset determinism

use proptest::prelude::*;
use serde_json::json;
use sha2::{Digest, Sha256};
use sotf_restoration_mask::{DenoisingMask, DenoisingState, features};

const BINS: usize = 513;
const FORMAT: &str = "sotf-expander-denoising-mask-v1";
const PROVENANCE: &str = "project-generated music/noise; GPL-3.0-or-later; no external audio";

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn serialize_model(
    weights: &[[f64; 8]; 6],
    bias: [f64; 8],
    output_weights: [f64; 8],
    output_bias: f64,
    deployment_admitted: bool,
) -> (Vec<u8>, String) {
    let val = json!({
        "format": FORMAT,
        "weights": weights,
        "bias": bias,
        "output_weights": output_weights,
        "output_bias": output_bias,
        "provenance": PROVENANCE,
        "deployment_admitted": deployment_admitted,
    });
    let bytes = serde_json::to_vec(&val).unwrap();
    let sha = sha256_hex(&bytes);
    (bytes, sha)
}

fn bounded_coeff() -> impl Strategy<Value = f64> {
    -15.5_f64..=15.5_f64
}

fn valid_model_strategy() -> impl Strategy<Value = DenoisingMask> {
    (
        prop::array::uniform6(prop::array::uniform8(bounded_coeff())),
        prop::array::uniform8(bounded_coeff()),
        prop::array::uniform8(bounded_coeff()),
        bounded_coeff(),
    )
        .prop_map(|(weights, bias, output_weights, output_bias)| {
            let (bytes, sha) = serialize_model(&weights, bias, output_weights, output_bias, false);
            DenoisingMask::from_json(&bytes, &sha).expect("valid bounded model must load")
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// INVARIANT: Valid bounded models load with exact SHA-256 and reject tampered hashes,
    /// `deployment_admitted = true`, and coefficients outside `[-16, 16]`.
    #[test]
    fn from_json_validates_hash_provenance_and_bounds(
        weights in prop::array::uniform6(prop::array::uniform8(bounded_coeff())),
        bias in prop::array::uniform8(bounded_coeff()),
        output_weights in prop::array::uniform8(bounded_coeff()),
        output_bias in bounded_coeff(),
        bad_mag in 16.01_f64..=100.0_f64,
        flip_idx in 0_usize..64,
    ) {
        let (bytes, sha) = serialize_model(&weights, bias, output_weights, output_bias, false);
        prop_assert!(DenoisingMask::from_json(&bytes, &sha).is_ok());

        // Single hex character mutation must fail identity check.
        let mut tampered = sha.into_bytes();
        tampered[flip_idx] = if tampered[flip_idx] == b'0' { b'1' } else { b'0' };
        let tampered_sha = String::from_utf8(tampered).unwrap();
        prop_assert!(DenoisingMask::from_json(&bytes, &tampered_sha).is_err());

        // deployment_admitted = true must be rejected.
        let (admitted_bytes, admitted_sha) =
            serialize_model(&weights, bias, output_weights, output_bias, true);
        prop_assert!(DenoisingMask::from_json(&admitted_bytes, &admitted_sha).is_err());

        // Out-of-bounds coefficient must be rejected.
        let (oob_bytes, oob_sha) =
            serialize_model(&weights, bias, output_weights, bad_mag, false);
        prop_assert!(DenoisingMask::from_json(&oob_bytes, &oob_sha).is_err());
    }

    /// INVARIANT: `DenoisingMask::predict` always maps `[0, 1]^6` to a finite probability
    /// in `[0.0, 1.0]`, and returns `None` for any feature outside `[0, 1]` or non-finite.
    #[test]
    fn predict_bounds_and_domain_rejection(
        model in valid_model_strategy(),
        feats in prop::array::uniform6(0.0_f64..=1.0_f64),
        bad_idx in 0_usize..6,
        bad_val in prop_oneof![
            -10.0_f64..-1e-6_f64,
            1.0001_f64..10.0_f64,
            Just(f64::NAN),
            Just(f64::INFINITY),
            Just(f64::NEG_INFINITY),
        ],
    ) {
        let pred = model.predict(&feats);
        prop_assert!(pred.is_some());
        let g = pred.unwrap();
        prop_assert!(g.is_finite());
        prop_assert!((0.0..=1.0).contains(&g), "predicted gain {g} outside [0, 1]");

        let mut bad_feats = feats;
        bad_feats[bad_idx] = bad_val;
        prop_assert_eq!(model.predict(&bad_feats), None);
    }

    /// INVARIANT: `features(power, previous, bin)` returns 6 finite normalized values in
    /// `[0, 1]` with `row[4] == bin / 512.0` for any valid non-silent spectrum, and `None`
    /// for out-of-range bin, wrong length, silence, negative, or overloaded power.
    #[test]
    fn features_normalization_and_validation(
        base_power in 1e-12_f64..=100.0_f64,
        prev_scale in 0.0_f64..=10.0_f64,
        bin in 0_usize..BINS,
        spike_bin in 0_usize..BINS,
        spike_val in 0.0_f64..=4000.0_f64,
    ) {
        let mut power = vec![base_power; BINS];
        power[spike_bin] = spike_val;
        let previous: Vec<f64> = power
            .iter()
            .map(|&p| (p * prev_scale).min(4096.0))
            .collect();

        let row = features(&power, &previous, bin).expect("valid non-silent power must yield features");
        for (k, &v) in row.iter().enumerate() {
            prop_assert!(v.is_finite() && (0.0..=1.0).contains(&v), "feature[{k}]={v} out of [0,1]");
        }
        prop_assert!((row[4] - bin as f64 / 512.0).abs() < 1e-15);

        // Out-of-range bin rejected.
        prop_assert_eq!(features(&power, &previous, BINS), None);
        // Short slice rejected.
        prop_assert_eq!(features(&power[..BINS - 1], &previous, bin), None);
        // All-zero silence rejected.
        let zeros = vec![0.0_f64; BINS];
        prop_assert_eq!(features(&zeros, &zeros, bin), None);
        // Overloaded power (> 4096.0) rejected.
        let mut overloaded = power.clone();
        overloaded[spike_bin] = 4096.5;
        prop_assert_eq!(features(&overloaded, &previous, bin), None);
        // Negative power rejected.
        let mut negative = power;
        negative[spike_bin] = -1e-6;
        prop_assert_eq!(features(&negative, &previous, bin), None);
    }

    /// INVARIANT: `DenoisingState` conserves `selected_bins + fallback_bins == source_hops * 513`,
    /// keeps boundary bins (0 and 512) and out-of-range bins on classical gain, bounds every
    /// selected gain in `[0.1, 1.0]`, freezes during draining, and resets deterministically.
    #[test]
    fn denoising_state_accounting_bounds_draining_and_reset(
        model in valid_model_strategy(),
        hops in 1_usize..=6,
        rate in prop::sample::select(vec![44_100.0_f64, 48_000.0, 96_000.0, 22_050.0]),
        amplitude in 1e-4_f32..=10.0_f32,
        classical in 0.0_f32..=1.0_f32,
        window_sum in 100.0_f32..=600.0_f32,
    ) {
        let mut state = DenoisingState::new(Some(model));
        let norms: Vec<f32> = (0..BINS)
            .map(|k| amplitude * (1.0 + ((k % 17) as f32) * 0.05))
            .collect();

        for _ in 0..hops {
            state.prepare(&norms, window_sum, rate);
        }

        let counters = state.counters();
        prop_assert_eq!(counters.source_hops, hops as u64);
        prop_assert_eq!(
            counters.selected_bins + counters.fallback_bins,
            counters.source_hops * BINS as u64
        );

        // Unsupported sample rate must fall back on every bin.
        if ![44_100.0, 48_000.0, 96_000.0].contains(&rate) {
            prop_assert_eq!(counters.selected_bins, 0);
            prop_assert_eq!(counters.fallback_bins, counters.source_hops * BINS as u64);
        }

        // Boundary bins and out-of-range bins always return classical gain untouched.
        prop_assert_eq!(state.gain(0, classical), classical);
        prop_assert_eq!(state.gain(BINS - 1, classical), classical);
        prop_assert_eq!(state.gain(BINS, classical), classical);

        // Every interior bin gain is finite; if selected (differs from sentinel -1.0),
        // it must lie within [0.1, 1.0].
        let mut snapshot = Vec::with_capacity(BINS);
        for k in 0..BINS {
            let g = state.gain(k, -1.0);
            snapshot.push(g);
            if g >= 0.0 {
                prop_assert!(g.is_finite() && (0.1..=1.0).contains(&g), "bin {k} gain {g} out of [0.1, 1.0]");
            }
        }

        // Draining freezes both counters and selected gains across further prepare calls.
        state.set_draining(true);
        state.prepare(&norms, window_sum, rate);
        prop_assert_eq!(state.counters(), counters);
        for (k, &expected) in snapshot.iter().enumerate() {
            prop_assert_eq!(state.gain(k, -1.0), expected);
        }

        // Reset clears counters/history and reproduces identical state on re-run.
        state.reset();
        prop_assert_eq!(state.counters().source_hops, 0);
        prop_assert_eq!(state.counters().selected_bins, 0);
        prop_assert_eq!(state.counters().fallback_bins, 0);
        for _ in 0..hops {
            state.prepare(&norms, window_sum, rate);
        }
        prop_assert_eq!(state.counters(), counters);
        for (k, &expected) in snapshot.iter().enumerate() {
            prop_assert_eq!(state.gain(k, -1.0), expected);
        }
    }
}
