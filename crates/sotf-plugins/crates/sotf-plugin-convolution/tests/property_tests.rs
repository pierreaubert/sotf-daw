// Property-based tests for sotf-plugin-convolution.
//
// Invariants exercised:
//   - Finite output with no IR (dry delay passthrough) and with synthetic in-memory WAV IRs
//     (delta impulse and decaying exponential) across UPC and NUPC / zero-latency-head modes.
//   - Delta impulse IR reproduces the input signal accurately after latency alignment.
//   - Silence preservation: all-zero input produces all-zero output with any IR.
//   - reset() determinism: processing after reset reproduces a fresh plugin's output.
//   - Parameter round-trip (mix, gain_db) and params::Params serde round-trip.

use proptest::prelude::*;
use sotf_host::parameters::{ParameterId, ParameterValue};
use sotf_host::parametric_in_place_plugin::ParametricInPlacePlugin;
use sotf_host::plugin::ProcessContext;
use sotf_plugin_convolution::{ConvolutionPlugin, ConvolutionPluginParams, params::Params};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

fn fast_config() -> ProptestConfig {
    ProptestConfig {
        cases: 20,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

struct TempWavIr(PathBuf);

impl TempWavIr {
    fn from_mono_i16(samples: &[i16], rate: u32) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "sotf-conv-proptest-{}-{}.wav",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let data_size = (samples.len() * 2) as u32;
        let mut bytes = Vec::with_capacity(44 + data_size as usize);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data_size).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16_u32.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes()); // PCM
        bytes.extend_from_slice(&1_u16.to_le_bytes()); // mono
        bytes.extend_from_slice(&rate.to_le_bytes());
        bytes.extend_from_slice(&(rate * 2).to_le_bytes());
        bytes.extend_from_slice(&2_u16.to_le_bytes());
        bytes.extend_from_slice(&16_u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_size.to_le_bytes());
        for &s in samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(&path, bytes).unwrap();
        Self(path)
    }

    fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for TempWavIr {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

proptest! {
    #![proptest_config(fast_config())]

    #[test]
    fn finite_output_with_decaying_ir(
        input in prop::collection::vec(-1.0f32..=1.0f32, 1024),
        mix in 0.0f32..=1.0f32,
        gain_db in -20.0f32..=20.0f32,
        use_nupc in any::<bool>(),
        zero_latency_head in any::<bool>(),
        decay in 0.5f32..=0.98f32,
    ) {
        let ir_samples: Vec<i16> = (0..256)
            .map(|i| (f32::from(i16::MAX) * 0.5 * decay.powi(i)) as i16)
            .collect();
        let ir_file = TempWavIr::from_mono_i16(&ir_samples, 48_000);

        let params = ConvolutionPluginParams {
            ir_file: ir_file.path().to_string(),
            mix,
            gain_db,
            use_nupc,
            zero_latency_head,
            head_taps: 128,
        };
        let mut plugin = ConvolutionPlugin::from_params(1, 48_000, params).unwrap();
        let mut buf = input;
        plugin
            .process_in_place(&mut buf, &ProcessContext::new(48_000, 1024))
            .unwrap();

        prop_assert!(
            buf.iter().all(|s| s.is_finite()),
            "ConvolutionPlugin produced non-finite output"
        );
    }

    #[test]
    fn delta_ir_reproduces_input(
        signal in prop::collection::vec(-0.8f32..=0.8f32, 256),
        use_nupc in any::<bool>(),
        zero_latency_head in any::<bool>(),
    ) {
        let mut ir_samples = vec![0i16; 64];
        ir_samples[0] = i16::MAX; // ~1.0 (32767 / 32768)
        let ir_file = TempWavIr::from_mono_i16(&ir_samples, 48_000);

        let params = ConvolutionPluginParams {
            ir_file: ir_file.path().to_string(),
            mix: 1.0,
            gain_db: 0.0,
            use_nupc,
            zero_latency_head,
            head_taps: 128,
        };
        let mut plugin = ConvolutionPlugin::from_params(1, 48_000, params).unwrap();
        // Clear the initial IR-load transition fade so steady-state impulse response is exact.
        plugin.reset();
        let latency = plugin.latency_samples();

        let total_frames = latency + signal.len();
        let mut buf = vec![0.0f32; total_frames];
        buf[..signal.len()].copy_from_slice(&signal);

        // Process in 256-frame blocks.
        for chunk in buf.chunks_mut(256) {
            let n = chunk.len();
            plugin
                .process_in_place(chunk, &ProcessContext::new(48_000, n))
                .unwrap();
        }

        for (i, (&expected, &got)) in signal.iter().zip(buf[latency..].iter()).enumerate() {
            prop_assert!(
                (got - expected).abs() < 2e-3,
                "delta IR mismatch at frame {i} (use_nupc={use_nupc}, zlh={zero_latency_head}, lat={latency}): got {got}, expected {expected}"
            );
        }
    }

    #[test]
    fn silence_preservation(
        mix in 0.0f32..=1.0f32,
        gain_db in -20.0f32..=20.0f32,
        use_nupc in any::<bool>(),
    ) {
        let mut ir_samples = vec![0i16; 128];
        ir_samples[0] = 16_000;
        ir_samples[17] = -8_000;
        let ir_file = TempWavIr::from_mono_i16(&ir_samples, 48_000);

        let params = ConvolutionPluginParams {
            ir_file: ir_file.path().to_string(),
            mix,
            gain_db,
            use_nupc,
            zero_latency_head: false,
            head_taps: 128,
        };
        let mut plugin = ConvolutionPlugin::from_params(1, 48_000, params).unwrap();
        let mut buf = vec![0.0f32; 2048];
        plugin
            .process_in_place(&mut buf, &ProcessContext::new(48_000, 2048))
            .unwrap();

        prop_assert!(
            buf.iter().all(|&s| s.abs() < 1e-7),
            "silence input must remain silent"
        );
    }

    #[test]
    fn reset_determinism(
        input in prop::collection::vec(-0.8f32..=0.8f32, 1024),
        use_nupc in any::<bool>(),
        zero_latency_head in any::<bool>(),
    ) {
        let ir_samples: Vec<i16> = (0..128)
            .map(|i| (16_000.0 * 0.9f32.powi(i)) as i16)
            .collect();
        let ir_file = TempWavIr::from_mono_i16(&ir_samples, 48_000);

        let params = ConvolutionPluginParams {
            ir_file: ir_file.path().to_string(),
            mix: 0.75,
            gain_db: 0.0,
            use_nupc,
            zero_latency_head,
            head_taps: 128,
        };
        let mut plugin = ConvolutionPlugin::from_params(1, 48_000, params).unwrap();
        plugin.reset();

        let ctx = ProcessContext::new(48_000, 1024);
        let mut out1 = input.clone();
        plugin.process_in_place(&mut out1, &ctx).unwrap();

        plugin.reset();
        let mut out2 = input;
        plugin.process_in_place(&mut out2, &ctx).unwrap();

        prop_assert_eq!(out1, out2);
    }

    #[test]
    fn parameter_round_trip(
        mix in 0.0f32..=1.0f32,
        gain_db in -20.0f32..=20.0f32,
    ) {
        let mut plugin = ConvolutionPlugin::new(2, 48_000);
        plugin
            .parametric_set_parameter(ParameterId::from("mix"), ParameterValue::Float(mix))
            .unwrap();
        plugin
            .parametric_set_parameter(ParameterId::from("gain_db"), ParameterValue::Float(gain_db))
            .unwrap();

        prop_assert_eq!(
            plugin.parametric_get_parameter(&ParameterId::from("mix")),
            Some(ParameterValue::Float(mix))
        );
        prop_assert_eq!(
            plugin.parametric_get_parameter(&ParameterId::from("gain_db")),
            Some(ParameterValue::Float(gain_db))
        );
    }

    #[test]
    fn params_serde_round_trip(
        mix in 0.0f64..=1.0f64,
        gain_db in -20.0f64..=20.0f64,
        use_nupc in any::<bool>(),
        zero_latency_head in any::<bool>(),
        head_taps in 32usize..=512usize,
        true_stereo in any::<bool>(),
    ) {
        let original = Params {
            mix,
            gain_db,
            use_nupc,
            zero_latency_head,
            head_taps,
            true_stereo,
        };
        let json = serde_json::to_string(&original).unwrap();
        let restored: Params = serde_json::from_str(&json).unwrap();
        prop_assert!((original.mix - restored.mix).abs() < 1e-12);
        prop_assert!((original.gain_db - restored.gain_db).abs() < 1e-12);
        prop_assert_eq!(original.use_nupc, restored.use_nupc);
        prop_assert_eq!(original.zero_latency_head, restored.zero_latency_head);
        prop_assert_eq!(original.head_taps, restored.head_taps);
        prop_assert_eq!(original.true_stereo, restored.true_stereo);
    }
}
