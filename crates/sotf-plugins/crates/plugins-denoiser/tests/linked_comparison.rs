#![cfg(feature = "deep-filter")]

use plugins_denoiser::deep_filter::{DEEP_FILTER_HOP, DeepFilterModel, LinkedDeepFilterModel};
use plugins_denoiser::deep_filter_config::DeepFilterConfig;
use plugins_inference::framed_audio::AudioFrameModel;
use std::path::PathBuf;

#[test]
fn compare_linked_and_independent_mono_models() {
    let config = DeepFilterConfig {
        model_path: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../models/deepfilternet2/DeepFilterNet2_onnx.tar.gz")
            .to_string_lossy()
            .into_owned(),
        sha256: "412e81d8d1779b8f925ac4b53472655a9f866c4af73dbf930ab587359f631628".into(),
        playout_packets: 4,
    };
    for opposed in [true, false] {
        let mut linked = LinkedDeepFilterModel::load(&config).unwrap();
        let mut mono = [
            DeepFilterModel::load(&config).unwrap(),
            DeepFilterModel::load(&config).unwrap(),
        ];
        assert_eq!(linked.latency_samples(), 2400);
        assert_eq!(mono[0].latency_samples(), linked.latency_samples());
        let mut linked_energy = [0f64; 2];
        let mut mono_energy = [0f64; 2];
        let mut difference_energy = [0f64; 2];
        let mut opposite_error = 0f32;
        let fixture = include_bytes!("data/deepfilter-v031/input.f32le");
        let fixture: Vec<f32> = fixture
            .chunks_exact(4)
            .map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap()))
            .collect();
        for packet in 0..64 {
            let mut inputs = [[0f32; DEEP_FILTER_HOP]; 2];
            for i in 0..DEEP_FILTER_HOP {
                let n = packet * DEEP_FILTER_HOP + i;
                inputs[0][i] = fixture[n];
                inputs[1][i] = if opposed {
                    -inputs[0][i]
                } else {
                    0.7 * fixture[(n + 17 * DEEP_FILTER_HOP) % fixture.len()]
                };
            }
            let source = std::array::from_fn(|i| inputs[i % 2][i / 2]);
            let mut output = [0f32; DEEP_FILTER_HOP * 2];
            linked.process(&source, &mut output).unwrap();
            let mut separate = [[0f32; DEEP_FILTER_HOP]; 2];
            for c in 0..2 {
                mono[c].process(&inputs[c], &mut separate[c]).unwrap();
            }
            for i in 0..DEEP_FILTER_HOP {
                opposite_error = opposite_error.max((output[2 * i] + output[2 * i + 1]).abs());
                for c in 0..2 {
                    let a = f64::from(output[2 * i + c]);
                    let b = f64::from(separate[c][i]);
                    linked_energy[c] += a * a;
                    mono_energy[c] += b * b;
                    difference_energy[c] += (a - b) * (a - b);
                }
            }
        }
        println!(
            "opposed={opposed} linked_energy={linked_energy:?} mono_energy={mono_energy:?} difference_energy={difference_energy:?} opposite_max_error={opposite_error}"
        );
        assert!(linked_energy.iter().all(|x| x.is_finite() && *x > 1e-6));
        assert!(mono_energy.iter().all(|x| x.is_finite() && *x > 1e-6));
        if opposed {
            assert!(opposite_error < 1e-6);
        }
    }
}
